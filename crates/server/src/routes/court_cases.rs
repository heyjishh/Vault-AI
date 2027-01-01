//! Court cases API (Phase B): search + competitor-shaped detail
//! over corpus-grouped cases. Auth required. Corpus case facts are
//! shared read (like Knowledge citations); matter links in the
//! detail are Space-gated with NO admin bypass — a linked matter is
//! shown only to members of its Space.
//!
//! The JSON store (`court_cases.json`) is populated lazily from
//! corpus documents, regrouping only when the corpus doc count
//! changes (grouping is idempotent, single-flight, and a no-op
//! while standby). The migration 011-014 Postgres tables are
//! reserved schema: nothing reads/writes them; the admin dry-run
//! below reports grouping counts and mutates nothing.
//!
//! Phase C adds DB-first lookup with a public-route delta attempt
//! (court_sync: allowlisted, no captcha automation — a wall means
//! needs_manual + official deep-link), structured manual import
//! (user checked the official portal), and matter linking
//! (Space editor/owner only, no admin bypass, audited).

use axum::extract::{Path, Query, State};
use axum::Json;
use legal_rag_auth::AuthUser;
use serde::{Deserialize, Serialize};

use crate::court_cases::{
    analysis_is_global, document_type_of, has_final_order, is_final_order, order_type_of,
    summary_is_global, CourtCase, DocInput, FacetCount, GroupingCounts, SearchHit, SearchQuery,
};

/// Private viewer = member of a Space whose matter is linked to
/// this case. No admin bypass, importer alone is not enough:
/// interim orders show only to the workspace that added the case.
fn is_private_viewer(state: &AppState, user: &legal_rag_auth::User, case_key: &str) -> bool {
    let roles = state.spaces.roles_for(&user.id);
    state.court_cases.links_for(case_key).iter().any(|link| {
        state.matters.get(&link.matter_id)
            .and_then(|m| m.space_id)
            .is_some_and(|sid| roles.contains_key(&sid))
    })
}

/// Case as this viewer may see it: interim/daily/unknown orders
/// (and anything derived from them) stripped for global viewers.
fn visible_case(case: &CourtCase, private: bool) -> CourtCase {
    let mut case = case.clone();
    if !private {
        case.documents.retain(is_final_order);
        if !summary_is_global(&case) {
            case.summary = None;
            case.headnote = None;
            case.key_facts.clear();
            case.summary_citations.clear();
        }
        if !has_final_order(&case) {
            case.practice_area = None;
            case.precedent_value = None;
        }
        case.analysis = None;
    }
    case.last_order_date = case.documents.iter()
        .filter_map(|d| d.order_date.clone()).max()
        .or_else(|| private.then(|| case.last_order_date.clone()).flatten());
    case
}

fn summary_includes_interim(case: &CourtCase) -> bool {
    case.summary_citations.iter().any(|c| {
        !case.documents.iter().any(|d| {
            is_final_order(d) && c.doc_id.is_some() && d.doc_id == c.doc_id
        })
    })
}
use crate::error::ApiError;
use crate::state::AppState;

/// One lock for summary + analysis LLM generation: quota check,
/// call and usage charge are atomic across BOTH endpoints, so
/// concurrent generations cannot all pass quota before charging.
fn llm_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn not_found(what: &str) -> ApiError {
    legal_rag_common::Error::NotFound(what.to_string()).into()
}

fn bad_request(msg: String) -> ApiError {
    legal_rag_common::Error::BadRequest(msg).into()
}

fn forbidden(msg: &str) -> ApiError {
    legal_rag_common::Error::Forbidden(msg.to_string()).into()
}

fn corpus_docs(state: &AppState) -> Vec<DocInput> {
    state
        .rag
        .corpus_documents_lean()
        .into_iter()
        .map(|(id, title, source_uri, decided_on)| DocInput {
            id,
            title,
            source_uri,
            decided_on,
            header_text: None,
        })
        .collect()
}

/// Regroup from corpus documents only when the corpus doc count
/// changed (watermark in the store, single-flight). Standby:
/// no-op — reads serve the loaded store, never save (the writer
/// owns the JSON file until promotion reload).
fn ensure_grouped(state: &AppState) {
    if state.is_standby() {
        return;
    }
    let count = state.rag.corpus_document_count();
    state.court_cases.group_if_changed(count, || corpus_docs(state));
    // G5: classify unchecked cases (title/order titles) so the
    // practice-area/precedent facets have stored data behind them.
    state.court_cases.ensure_facets();
}

/// Citation text variants for chunk-content search: long-form
/// type phrase, bare "N of YEAR", INSC alias and party name
/// when known. Title + upper case (header OCR is usually one
/// or the other); wildcards stripped by the store layer.
fn citation_needles(case: &CourtCase) -> Vec<String> {
    let (Some(number), Some(year)) = (&case.case_number, case.case_year) else {
        return Vec::new();
    };
    let phrase = match case.case_type.as_deref() {
        Some("CA") => Some("Civil Appeal"),
        Some("CRLA") => Some("Criminal Appeal"),
        Some("SLPC") => Some("Special Leave Petition (Civil)"),
        Some("SLPCRL") => Some("Special Leave Petition (Criminal)"),
        Some("WPC") => Some("Writ Petition (Civil)"),
        Some("WPCRL") => Some("Writ Petition (Criminal)"),
        Some("WP") => Some("Writ Petition"),
        Some("RP") => Some("Review Petition"),
        _ => None,
    };
    let mut base: Vec<String> = Vec::new();
    if let Some(p) = phrase {
        base.push(format!("{p} No. {number} of {year}"));
    }
    if let Some(ty) = &case.case_type {
        base.push(format!("{ty} No. {number} of {year}"));
    }
    base.push(format!("{number} of {year}"));
    if let Some(insc) = case.aliases.get("insc") {
        base.push(insc.clone());
        if let Some(num) = insc.split_whitespace().last() {
            base.push(format!("INSC {num}"));
        }
    }
    if let Some(party) = case.petitioners.first().filter(|p| p.len() >= 5) {
        base.push(party.clone());
    } else if let Some(title) = case.title.as_ref().filter(|t| t.len() >= 5) {
        base.push(title.clone());
    }
    let mut out: Vec<String> = Vec::new();
    for n in base {
        for v in [n.clone(), n.to_uppercase()] {
            if !out.contains(&v) {
                out.push(v);
            }
        }
    }
    out.truncate(16);
    out
}

/// Chunk-content merge: bounded header-chunk text search by
/// citation variants, then per candidate doc verify from its
/// own header text (document_text + header citation
/// extraction) that identity == this case's canonical key —
/// a chunk merely citing the case never merges. Final orders
/// only (INSC neutral citation or JUDGMENT header, no interim
/// signal). A registry-known non-corpus doc (user upload) is
/// never merged into the global case; an orphan chunk (no
/// documents row) is the exact gap this closes.
async fn merge_chunk_content_on_demand(
    state: &AppState,
    case: &CourtCase,
) -> Option<CourtCase> {
    let needles = citation_needles(case);
    if needles.is_empty() {
        return None;
    }
    let hits = state.rag.search_chunks_text(&needles, 50).await.ok()?;
    let mut doc_ids: Vec<String> = Vec::new();
    for h in hits {
        if !doc_ids.contains(&h.doc_id) {
            doc_ids.push(h.doc_id);
        }
    }
    for doc_id in doc_ids.into_iter().take(20) {
        let known = state
            .rag
            .documents_where(|d| d.id == doc_id)
            .into_iter()
            .next();
        if let Some(d) = &known {
            if !d.is_corpus() {
                continue; // user upload: never global case facts
            }
        }
        let Ok(header) = state.rag.document_text(&doc_id, 4000).await else {
            continue;
        };
        let upper = header.to_uppercase();
        // Court guard: header type/number/year alone could be
        // another court's same-numbered case.
        let court_ok = if case.court_code == "SC" {
            upper.contains("SUPREME COURT")
        } else if case.court_code.starts_with("HC") {
            upper.contains("HIGH COURT")
        } else {
            true
        };
        if !court_ok {
            continue;
        }
        let Some(h) = crate::court_cases::extract_header_citation(&header) else {
            continue;
        };
        let identity_ok = match (&case.cnr, &h.cnr) {
            (Some(want), Some(got)) => want == got,
            _ => crate::court_cases::canonical_key(
                &case.court_code,
                case.bench_code.as_deref(),
                h.case_type.as_deref(),
                h.number.as_deref(),
                h.year,
                None,
            ) == case.canonical_key,
        };
        if !identity_ok {
            continue;
        }
        // Final only: INSC citation or JUDGMENT header, and no
        // interim/interlocutory signal anywhere in the header.
        let interim = upper.contains("INTERIM") || upper.contains("INTERLOCUTORY");
        let is_final = !interim && (h.insc.is_some() || upper.contains("JUDGMENT")
            || upper.contains("JUDGEMENT"));
        if !is_final {
            continue;
        }
        let (title, source_uri, order_date) = match &known {
            Some(d) => (
                Some(d.title.clone()),
                d.source_uri.clone(),
                d.meta.decided_on.clone(),
            ),
            None => (
                case.title.clone().or_else(|| {
                    Some(format!(
                        "{} No. {} of {} — final order",
                        case.case_type.as_deref().unwrap_or("Case"),
                        case.case_number.as_deref().unwrap_or(""),
                        case.case_year.map(|y| y.to_string()).unwrap_or_default(),
                    ))
                }),
                format!("chunk-content://{doc_id}"),
                None,
            ),
        };
        if state.court_cases.merge_chunk_content(
            &case.canonical_key,
            &doc_id,
            title,
            source_uri,
            order_date,
            h.insc.clone(),
        ) {
            return state.court_cases.get(&case.canonical_key);
        }
    }
    None
}

/// Lookup/summary on a stub with no documents: scan corpus docs
/// for this canonical identity and group matching ones in, even
/// when the grouping watermark says unchanged (parser fixes and
/// pre-existing stubs must not stay empty beside a full corpus).
async fn merge_corpus_on_demand(state: &AppState, case: CourtCase) -> CourtCase {
    if !case.documents.is_empty() || state.is_standby() {
        return case;
    }
    let (Some(number), Some(year)) = (&case.case_number, case.case_year) else {
        return case;
    };
    let docs = corpus_docs(state);
    let mut matching: Vec<DocInput> = docs.iter().filter(|d| {
        let hay = format!("{} {}", d.source_uri, d.title);
        hay.contains(number.as_str()) && hay.contains(&year.to_string())
            && crate::court_cases::parse_document(d)
                .is_some_and(|p| p.canonical_key == case.canonical_key)
    }).cloned().collect();
    if matching.is_empty() {
        // Header extraction: party-named SC/HC docs carry the
        // case number only in first-page text. Candidates are
        // same-court docs decided in/after the filing year
        // (CA 1926/2010 was decided 2025 — filing-year-only
        // filtering excluded its judgment), newest first so
        // the bounded scan hits recent decisions before cap.
        let decision_year = |d: &DocInput| -> Option<i64> {
            d.decided_on.as_deref().and_then(|x| x.get(..4)).and_then(|y| y.parse().ok())
                .or_else(|| d.source_uri.split('/').find_map(|seg| {
                    let y: i64 = seg.get(..4)?.parse().ok()?;
                    (1900..=2100).contains(&y).then_some(y)
                }))
        };
        let mut candidates: Vec<DocInput> = docs.into_iter().filter(|d| {
            let uri = d.source_uri.to_uppercase();
            let court_ok = if case.court_code == "SC" {
                uri.contains("/SC/") || uri.contains("SUPREME")
            } else if case.court_code.starts_with("HC") {
                uri.contains("/HC") || uri.contains("HIGH")
            } else {
                uri.contains("/SC/") || uri.contains("SUPREME")
                    || uri.contains("/HC") || uri.contains("HIGH")
            };
            court_ok && decision_year(d).is_none_or(|y| y >= year)
        }).collect();
        candidates.sort_by(|a, b| decision_year(b).cmp(&decision_year(a))
            .then_with(|| a.source_uri.cmp(&b.source_uri)));
        let mut scanned = 0;
        for mut d in candidates {
            if scanned >= 500 { break; }
            scanned += 1;
            d.header_text = state.rag.document_text(&d.id, 4000).await.ok()
                .filter(|t| !t.trim().is_empty());
            if d.header_text.is_some()
                && crate::court_cases::parse_document(&d)
                    .is_some_and(|p| p.canonical_key == case.canonical_key) {
                matching.push(d);
            }
        }
    }
    if !matching.is_empty() {
        state.court_cases.group_documents(&matching);
        return state.court_cases.get(&case.canonical_key).unwrap_or(case);
    }
    // Chunk-content citation search: the judgment may be
    // chunked in SereneDB under a wrong filename or with no
    // documents row at all (CA 1926/2010 / 2025 INSC 1407
    // shape) — invisible above, but its header chunk carries
    // the citation. Bounded needles, header verification
    // against the canonical key, final orders only.
    if let Some(merged) = merge_chunk_content_on_demand(state, &case).await {
        return merged;
    }
    // SC miss: fill from AWS Open Data (CC-BY) metadata scan —
    // corpus grouping alone left stubs at 0 orders when the
    // judgment was never ingested into prod documents.
    if case.court_code == "SC" {
        if let Some(ty) = case.case_type.as_deref() {
            let insc = case.aliases.get("insc").map(String::as_str);
            if let Some(rec) = crate::open_data::fetch_sc_fill(ty, number, year, insc).await {
                let now = chrono::Utc::now().to_rfc3339();
                state.court_cases.apply_open_data(&[rec], &[], false, &now);
                return state.court_cases.get(&case.canonical_key).unwrap_or(case);
            }
        }
    }
    case
}

/// Shared-fact write gate: a case linked to matters may be
/// written (import/refresh/alias/relation/summary-force) only
/// by a Space editor/owner of EVERY linked matter — one
/// workspace must not rewrite another's shared case facts.
/// Unlinked cases are writable by any authenticated user
/// (audited, importer id in provenance). Ok(true) = unlinked.
fn require_shared_write(
    state: &AppState,
    user: &legal_rag_auth::User,
    case_key: &str,
) -> Result<bool, ApiError> {
    let links = state.court_cases.links_for(case_key);
    if links.is_empty() {
        return Ok(true);
    }
    let roles = state.spaces.roles_for(&user.id);
    let editor_everywhere = links.iter().all(|l| {
        state.matters.get(&l.matter_id).is_some_and(|m| {
            m.space_id.as_ref().is_some_and(|sid| {
                roles.get(sid).is_some_and(|r| crate::spaces::role_can_edit(r))
            })
        })
    });
    if editor_everywhere {
        Ok(false)
    } else {
        Err(forbidden(
            "this case is linked to a workspace — only Space editors of every linked workspace can change its shared facts",
        ))
    }
}

/// Audit a shared-fact write (unlinked cases have no matter to
/// hang the audit on; the activity row is the record).
fn audit_shared(state: &AppState, user: &legal_rag_auth::User, title: &str, key: &str) {
    if let Err(e) = state.activity.record(crate::activity::ActivityEvent::new(
        &user.id, &user.email, "case", title, key, "", 0, 0,
    )) {
        tracing::error!(error = %e, "court-case shared-write audit not persisted");
    }
}

#[derive(Deserialize)]
pub struct SearchParams {
    /// Registry family code (court type), e.g. high_court.
    pub court_type: Option<String>,
    pub court: Option<String>,
    pub bench: Option<String>,
    pub case_type: Option<String>,
    pub number: Option<String>,
    pub year: Option<i64>,
    pub cnr: Option<String>,
    pub diary: Option<String>,
    pub alias: Option<String>,
    pub status: Option<String>,
    pub judge: Option<String>,
    pub advocate: Option<String>,
    pub document_type: Option<String>,
    pub summary_available: Option<bool>,
    /// G5 inferred facets: practice_area (e.g. tax), precedent
    /// (high|medium|low).
    pub practice_area: Option<String>,
    pub precedent: Option<String>,
    pub q: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Serialize)]
pub struct LatestOrder {
    pub title: Option<String>,
    pub order_date: Option<String>,
    pub order_type: String,
}

#[derive(Serialize)]
pub struct CaseSummary {
    #[serde(flatten)]
    pub case: CourtCase,
    pub orders_count: usize,
    pub official_deep_link: Option<String>,
    pub official_deep_link_kind: Option<String>,
    /// Registry family (court type) code + display name.
    pub court_type: Option<String>,
    pub court_type_label: Option<String>,
    pub court_label: Option<String>,
    pub bench_label: Option<String>,
    /// Why this hit matched; exact identifier hits sort first.
    pub match_reason: String,
    pub exact: bool,
    pub latest_order: Option<LatestOrder>,
    pub document_types: Vec<String>,
    pub summary_available: bool,
    /// Where the case facts came from (source, never importer ids).
    pub provenance_label: String,
    /// fresh | stale | not_synced
    pub freshness: String,
    /// False = final order not found (interim, if any, is private).
    pub final_order_found: bool,
}

#[derive(Serialize)]
pub struct SearchMiss {
    pub needs_manual: bool,
    pub stub: bool,
    pub canonical_key: Option<String>,
    pub fallback: Vec<FallbackStep>,
}

#[derive(Serialize)]
pub struct SearchResponse {
    pub results: Vec<CaseSummary>,
    pub total: usize,
    /// Present when only a tracked stub shell is known: search
    /// miss is never an empty dead-end.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub miss: Option<SearchMiss>,
    pub facets: std::collections::BTreeMap<String, Vec<FacetCount>>,
    /// Facets with no data behind them — named, never faked.
    pub unavailable_facets: Vec<&'static str>,
}

/// Human provenance from the case source tag.
fn provenance_label(source: &str) -> String {
    if source == "chunk-content" {
        "Corpus chunk content".into()
    } else if source == "corpus" {
        "Corpus records".into()
    } else if source.starts_with("aws-open-data") {
        "Open data (AWS / Dattam Labs)".into()
    } else if source.starts_with("cause-list") {
        "Cause list".into()
    } else if source == "official-manual" {
        "Official portal (manual import)".into()
    } else if source == "public-orders" {
        "Official public orders".into()
    } else if source == "user-lookup" {
        "User lookup".into()
    } else {
        source.to_string()
    }
}

/// (url, kind): kind is `portal_search_unverified` for a
/// template-filled per-case link (parameters unverified against
/// the live portal — the UI must say so) or `portal_home`.
/// A template whose identity placeholders the case lacks is
/// omitted (falls back to the portal home), never filled blank.
fn deep_link(case: &CourtCase) -> Option<(String, &'static str)> {
    let r = crate::court_registry::registry();
    if let Some(template) = r.court(&case.court_code).and_then(|c| c.deep_link_template.as_ref()) {
        let identity_present = [
            ("{bench}", case.bench_code.is_some()),
            ("{case_type}", case.case_type.is_some()),
            ("{case_number}", case.case_number.is_some()),
            ("{case_year}", case.case_year.is_some()),
            ("{cnr}", case.cnr.is_some()),
        ]
        .iter()
        .all(|(ph, present)| !template.contains(ph) || *present);
        if identity_present {
            return Some((
                crate::court_registry::fill_deep_link_template(
                    template,
                    case.bench_code.as_deref(),
                    case.case_type.as_deref(),
                    case.case_number.as_deref(),
                    case.case_year,
                    case.cnr.as_deref(),
                ),
                "portal_search_unverified",
            ));
        }
    }
    if let Some(bench) = &case.bench_code {
        if let Some(b) = r.benches.iter().find(|b| &b.code == bench) {
            if let Some(u) = b.deep_link.clone().or_else(|| b.portal_url.clone()) {
                return Some((u, "portal_home"));
            }
        }
    }
    r.court(&case.court_code)
        .and_then(|c| c.deep_link.clone().or_else(|| c.portal_url.clone()))
        .map(|u| (u, "portal_home"))
}

fn summary(hit: SearchHit) -> CaseSummary {
    // Global search: final orders only, whoever is searching.
    let mut case = visible_case(&hit.case, false);
    let final_order_found = has_final_order(&case);
    let orders_count = case.documents.len();
    let latest_order = case
        .documents
        .iter()
        .max_by(|a, b| a.order_date.cmp(&b.order_date).then(a.content_hash.cmp(&b.content_hash)))
        .map(|d| LatestOrder {
            title: d.title.clone(), order_date: d.order_date.clone(),
            order_type: order_type_of(d).to_string(),
        });
    let mut document_types: Vec<String> = case
        .documents
        .iter()
        .map(|d| document_type_of(&d.source_uri).to_string())
        .collect();
    document_types.sort();
    document_types.dedup();
    if document_types.is_empty() {
        document_types.push("none".into());
    }
    let summary_available = (case.summary.is_some() || case.headnote.is_some())
        && summary_is_global(&case);
    let freshness = if case.last_synced_at.is_none() {
        "not_synced".to_string()
    } else {
        sync_state_of(&case).to_string()
    };
    let provenance_label = provenance_label(&case.source);
    let reg = crate::court_registry::registry();
    let court_row = reg.court(&case.court_code);
    let court_type = court_row.map(|c| c.family.clone());
    let court_type_label = court_type.as_ref().and_then(|f| {
        reg.families().into_iter().find(|x| &x.code == f).map(|x| x.name.clone())
    });
    let court_label = court_row.map(|c| c.name.clone());
    let bench_label = case.bench_code.as_ref().and_then(|b| {
        reg.benches.iter().find(|x| &x.code == b).map(|x| x.name.clone())
    });
    let (official_deep_link, kind) = match deep_link(&case) {
        Some((u, k)) => (Some(u), Some(k.to_string())),
        None => (None, None),
    };
    case.documents.clear();
    case.hearings.clear();
    // Search results never carry aliases (GSTIN etc.),
    // provenance (importer ids, source URLs), S3 URIs
    // (documents cleared above) or summary text (preview loads
    // it from the summary endpoint).
    case.aliases.clear();
    case.provenance = serde_json::json!({});
    case.summary = None;
    case.headnote = None;
    case.key_facts.clear();
    case.summary_citations.clear();
    case.analysis = None; // preview loads it from the analysis endpoint
    CaseSummary {
        case,
        orders_count,
        official_deep_link,
        official_deep_link_kind: kind,
        court_type,
        court_type_label,
        court_label,
        bench_label,
        match_reason: hit.match_reason,
        exact: hit.exact,
        latest_order,
        document_types,
        summary_available,
        provenance_label,
        freshness,
        final_order_found,
    }
}

pub async fn search(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Query(p): Query<SearchParams>,
) -> Json<SearchResponse> {
    ensure_grouped(&state);
    let reg = crate::court_registry::registry();
    // Court type = registry family, resolved to its court codes;
    // an unknown family matches nothing, never everything.
    let courts = p.court_type.as_ref().map(|family| {
        reg.courts(Some(family), None).into_iter().map(|c| c.code.clone()).collect()
    });
    let cap = |v: Option<String>| v.map(|s| s.chars().take(200).collect::<String>());
    // Normalise: court alias -> registry code, CNR stripped,
    // messy number -> type/number/year.
    let cnr_norm = p.cnr.as_ref()
        .map(|c| c.chars().filter(|ch| !ch.is_whitespace() && *ch != '-')
            .collect::<String>().to_uppercase())
        .filter(|c| !c.is_empty());
    let court_norm = p.court.as_ref().map(|c| {
        reg.courts(None, None).into_iter()
            .find(|r| crate::court_cases::court_alias_eq(&r.code, c))
            .map(|r| r.code.clone()).unwrap_or_else(|| c.trim().to_uppercase())
    });
    let parsed_num = p.number.as_deref()
        .and_then(crate::court_cases::parse_case_number_input);
    let query = SearchQuery {
            court: court_norm.clone(),
            courts,
            bench: p.bench.clone(),
            case_type: p.case_type.clone()
                .or_else(|| parsed_num.as_ref().and_then(|(t, _, _)| t.clone())),
            number: parsed_num.as_ref().map(|(_, n, _)| n.clone()).or_else(|| p.number.clone()),
            year: p.year.or_else(|| parsed_num.as_ref().and_then(|(_, _, y)| *y)),
            cnr: cnr_norm.clone(),
            diary: cap(p.diary),
            alias: p.alias,
            status: cap(p.status),
            judge: cap(p.judge),
            advocate: cap(p.advocate),
            document_type: p.document_type,
            summary_available: p.summary_available,
            practice_area: cap(p.practice_area),
            precedent: cap(p.precedent),
            q: cap(p.q),
            limit: p.limit.unwrap_or(50),
        };
    let mut page = state.court_cases.search_page(
        &query,
        &|code| reg.court(code).map(|c| c.family.clone()),
    );
    // Search miss with a full identifier: create/return the
    // tracked stub shell (lookup path) + fallback, never empty.
    // Root cause of empty prod results: court_cases only holds
    // grouped corpus + ingested rows; a case not yet grouped/
    // ingested (backfill/open-data not run for it) had no row.
    let identifier = cnr_norm.is_some()
        || (court_norm.is_some() && query.number.is_some()
            && query.year.is_some() && query.case_type.is_some());
    if page.total == 0 && identifier {
        let body = LookupRequest {
            court: court_norm.clone(), bench: p.bench.clone(),
            case_type: query.case_type.clone(), number: query.number.clone(),
            year: query.year, cnr: cnr_norm.clone(),
            aliases: Default::default(), relations: vec![],
        };
        if resolve_lookup(&state, &user, &body).is_ok() {
            page = state.court_cases.search_page(
                &query,
                &|code| reg.court(code).map(|c| c.family.clone()),
            );
        }
    }
    // Existing stub with no orders: search must also merge
    // corpus on demand (lookup/summary did; search showed the
    // empty stub forever).
    if identifier && page.hits.iter().any(|h| h.case.documents.is_empty()) {
        for hit in &page.hits {
            if hit.case.documents.is_empty() {
                merge_corpus_on_demand(&state, hit.case.clone()).await;
            }
        }
        page = state.court_cases.search_page(
            &query,
            &|code| reg.court(code).map(|c| c.family.clone()),
        );
    }
    let miss = if identifier && page.total > 0
        && page.hits.iter().all(|h| h.case.documents.is_empty()
            && h.case.title.is_none() && h.case.status.is_none())
    {
        let case = page.hits[0].case.clone();
        Some(SearchMiss {
            needs_manual: true, stub: true,
            canonical_key: Some(case.canonical_key.clone()),
            fallback: fallback_chain(&state, &case),
        })
    } else { None };
    // Facet labels from the registry where codes are not readable.
    let mut facets = page.facets;
    for (dim, list) in facets.iter_mut() {
        for f in list.iter_mut() {
            f.label = match dim.as_str() {
                "court_type" => reg
                    .families()
                    .into_iter()
                    .find(|x| x.code == f.value)
                    .map(|x| x.name.clone())
                    .unwrap_or_else(|| f.value.clone()),
                "court" => reg
                    .court(&f.value)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| f.value.clone()),
                "bench" => reg
                    .benches
                    .iter()
                    .find(|b| b.code == f.value)
                    .map(|b| b.name.clone())
                    .unwrap_or_else(|| f.value.clone()),
                "summary_available" => {
                    if f.value == "available" { "Summary available".into() } else { "No summary".into() }
                }
                "precedent" => format!("{} (inferred)", match f.value.as_str() {
                    "high" => "High", "medium" => "Medium", "low" => "Low",
                    other => other,
                }),
                "practice_area" => format!("{} (inferred)", f.value.replace('_', " ")),
                _ => f.value.clone(),
            };
        }
    }
    // G5: a facet is unavailable only when no case carries the
    // inferred value yet — where present it is a real facet above.
    let (has_area, has_precedent) = state.court_cases.facet_availability();
    let mut unavailable_facets = Vec::new();
    if !has_area { unavailable_facets.push("practice_area"); }
    if !has_precedent { unavailable_facets.push("precedent"); }
    Json(SearchResponse {
        results: page.hits.into_iter().map(summary).collect(),
        total: page.total,
        miss,
        facets,
        unavailable_facets,
    })
}

#[derive(Serialize)]
pub struct LinkedMatter {
    pub matter_id: String,
    pub title: String,
    pub space_id: Option<String>,
}

/// Competitor-shaped detail: case header, orders timeline sorted
/// by date, hearingHistory, provenance, official deep-link.
/// Order as shown in detail: title/date/hash only — never the
/// raw S3 bucket key or source URI.
#[derive(Serialize)]
pub struct OrderView {
    pub title: Option<String>,
    pub order_date: Option<String>,
    pub content_hash: String,
    /// Corpus document id for the in-app viewer; None for
    /// imported orders that only have an official link.
    pub doc_id: Option<String>,
    pub document_type: String,
    /// Official https link only — never an s3:// corpus key.
    pub source_url: Option<String>,
    /// final | interim | daily | unknown
    pub order_type: String,
    /// True for non-final orders (private to linked Space members).
    pub private: bool,
}

#[derive(Serialize)]
pub struct CaseDetail {
    pub case: CourtCase,
    pub orders: Vec<OrderView>,
    #[serde(rename = "hearingHistory")]
    pub hearing_history: Vec<crate::court_cases::CaseHearing>,
    pub provenance: serde_json::Value,
    pub official_deep_link: Option<String>,
    pub official_deep_link_kind: Option<String>,
    pub last_synced_at: Option<String>,
    pub linked_matters: Vec<LinkedMatter>,
    /// fresh | stale | needs_manual (Phase C lookup/sync state).
    pub sync_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_reason: Option<String>,
    /// Phase F adapter config for this case's court.
    pub identifier_schemes: Vec<crate::court_registry::IdentifierScheme>,
    pub adapter_note: Option<String>,
    /// G4: everything found, ready to prefill a workspace/case
    /// form, with a per-field source/missing label.
    pub prefill: CasePrefill,
    /// G4b: the 6-step fallback chain (found/missing/action per
    /// step) so a lookup miss is never a blank dead-end.
    pub fallback: Vec<FallbackStep>,
    pub final_order_found: bool,
    /// Caller is a linked-Space member and sees interim orders.
    pub private_orders_visible: bool,
}

/// One prefill field with where it came from (or that it is
/// missing — the UI labels it, never leaves a silent blank).
#[derive(Serialize, Clone)]
pub struct FieldSource {
    pub field: String,
    pub label: String,
    pub value: Option<String>,
    pub source: Option<String>,
    pub missing: bool,
}

/// G4 prefill: dropdown codes+labels, parties/advocates, CNR,
/// dates and orders provenance for Add-to-Workspace / New Case.
#[derive(Serialize, Clone)]
pub struct CasePrefill {
    pub canonical_key: String,
    pub title: Option<String>,
    pub family: Option<String>,
    pub court_code: String,
    pub court_label: Option<String>,
    pub bench_code: Option<String>,
    pub bench_label: Option<String>,
    pub case_type: Option<String>,
    /// Display form "CP 123/2024" for the matter case_number.
    pub case_number: Option<String>,
    pub cnr: Option<String>,
    pub status: Option<String>,
    pub filing_date: Option<String>,
    pub next_hearing_date: Option<String>,
    pub last_order_date: Option<String>,
    pub petitioners: Vec<String>,
    pub respondents: Vec<String>,
    pub advocates: Vec<String>,
    pub judges: Vec<String>,
    pub orders_count: usize,
    pub provenance_label: String,
    /// True when nothing but the identity is known (lookup shell):
    /// adding it creates a tracked stub, not a full case.
    pub stub: bool,
    pub field_sources: Vec<FieldSource>,
}

#[derive(Serialize)]
pub struct FallbackLink {
    pub label: String,
    pub url: String,
    /// official | secondary (link-out only, never scraped)
    pub kind: String,
}

#[derive(Serialize)]
pub struct NearMatch {
    pub canonical_key: String,
    pub title: Option<String>,
    pub court_code: String,
    pub label: String,
}

/// One G4b fallback step: found | missing | not_applicable | action.
#[derive(Serialize)]
pub struct FallbackStep {
    pub step: u8,
    pub key: String,
    pub label: String,
    pub status: String,
    pub detail: String,
    pub links: Vec<FallbackLink>,
    pub near_matches: Vec<NearMatch>,
    /// UI action hint: manual_import | add_to_workspace | null.
    pub action: Option<String>,
}

fn case_number_display(case: &CourtCase) -> Option<String> {
    match (&case.case_type, &case.case_number, case.case_year) {
        (Some(t), Some(n), Some(y)) => Some(format!("{t} {n}/{y}")),
        (Some(t), Some(n), None) => Some(format!("{t} {n}")),
        (None, Some(n), Some(y)) => Some(format!("{n}/{y}")),
        (None, Some(n), None) => Some(n.clone()),
        _ => None,
    }
}

fn prefill_of(case: &CourtCase) -> CasePrefill {
    let reg = crate::court_registry::registry();
    let court_row = reg.court(&case.court_code);
    let court_label = court_row.map(|c| c.name.clone());
    let bench_label = case.bench_code.as_ref().and_then(|b| {
        reg.benches.iter().find(|x| &x.code == b).map(|x| x.name.clone())
    });
    let provenance = provenance_label(&case.source);
    let filing_date = case.filing_date.clone().or_else(|| case.registration_date.clone());
    let parties = [case.petitioners.join(", "), case.respondents.join(", ")]
        .into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" vs ");
    let rows: Vec<(&str, &str, Option<String>)> = vec![
        ("title", "Case title", case.title.clone()),
        ("court", "Court", court_label.clone().or_else(|| Some(case.court_code.clone()))),
        ("bench", "Bench", bench_label.clone().or_else(|| case.bench_code.clone())),
        ("case_type", "Case type", case.case_type.clone()),
        ("case_number", "Case number", case_number_display(case)),
        ("cnr", "CNR", case.cnr.clone()),
        ("status", "Status", case.status.clone()),
        ("filing_date", "Filing date", filing_date.clone()),
        ("next_hearing_date", "Next hearing", case.next_hearing_date.clone()),
        ("parties", "Parties", (!parties.is_empty()).then_some(parties)),
        ("advocates", "Advocates",
            (!case.advocates.is_empty()).then(|| case.advocates.join(", "))),
        ("orders", "Orders", (!case.documents.is_empty())
            .then(|| format!("{} order(s) on record", case.documents.len()))),
    ];
    let field_sources = rows.into_iter().map(|(field, label, value)| FieldSource {
        missing: value.is_none(),
        source: value.as_ref().map(|_| provenance.clone()),
        field: field.to_string(),
        label: label.to_string(),
        value,
    }).collect();
    CasePrefill {
        canonical_key: case.canonical_key.clone(),
        title: case.title.clone(),
        family: court_row.map(|c| c.family.clone()),
        court_code: case.court_code.clone(),
        court_label,
        bench_code: case.bench_code.clone(),
        bench_label,
        case_type: case.case_type.clone(),
        case_number: case_number_display(case),
        cnr: case.cnr.clone(),
        status: case.status.clone(),
        filing_date,
        next_hearing_date: case.next_hearing_date.clone(),
        last_order_date: case.last_order_date.clone(),
        petitioners: case.petitioners.clone(),
        respondents: case.respondents.clone(),
        advocates: case.advocates.clone(),
        judges: case.judges.clone(),
        orders_count: case.documents.len(),
        provenance_label: provenance,
        stub: case.title.is_none() && case.petitioners.is_empty()
            && case.documents.is_empty() && case.status.is_none(),
        field_sources,
    }
}

fn url_encode(s: &str) -> String {
    s.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' =>
            (b as char).to_string(),
        _ => format!("%{b:02X}"),
    }).collect()
}

/// G4b fallback chain over existing state only: corpus, open-data
/// and cause-list facts already merged into court_cases, then
/// secondary public link-outs (never scraped), user-assisted
/// official import, and a tracked stub. Every step is labelled
/// found/missing/not-applicable/action — no blank dead-end.
fn fallback_chain(state: &AppState, case: &CourtCase) -> Vec<FallbackStep> {
    let reg = crate::court_registry::registry();
    let family = reg.court(&case.court_code).map(|c| c.family.as_str());
    let mut sources = vec![case.source.clone()];
    if let Some(s) = case.provenance.get("last_source").and_then(|v| v.as_str()) {
        sources.push(s.to_string());
    }
    let has_source = |prefix: &str| sources.iter().any(|s| s.starts_with(prefix));
    let corpus_docs = case.documents.iter().filter(|d| d.doc_id.is_some()).count();
    let step = |n: u8, key: &str, label: &str, status: &str, detail: String| FallbackStep {
        step: n, key: key.into(), label: label.into(), status: status.into(),
        detail, links: vec![], near_matches: vec![], action: None,
    };
    let mut out = vec![
        step(1, "db_corpus", "Our records (corpus)",
            if corpus_docs > 0 || (has_source("corpus") && !case.documents.is_empty()) {
                "found"
            } else { "missing" },
            if case.documents.is_empty() {
                "No corpus orders for this case yet.".into()
            } else {
                format!("{} order(s) on record ({} with corpus text).",
                    case.documents.len(), corpus_docs)
            }),
        step(2, "open_data", "Open data (High Court / Supreme Court)",
            if has_source("aws-open-data") { "found" }
            else if matches!(family, Some("high_court") | Some("supreme_court")) { "missing" }
            else { "not_applicable" },
            if has_source("aws-open-data") {
                "Merged from the AWS / Dattam Labs open-data index.".into()
            } else if matches!(family, Some("high_court") | Some("supreme_court")) {
                "Not in the open-data index we have merged so far.".into()
            } else {
                "Open-data index covers High Courts and the Supreme Court only.".into()
            }),
        step(3, "cause_lists", "Cause lists",
            if has_source("cause-list")
                || case.hearings.iter().any(|h| h.cause_list_type.is_some()) {
                "found"
            } else { "missing" },
            if case.hearings.is_empty() {
                "No cause-list hearing on record.".into()
            } else {
                format!("{} hearing(s) on record.", case.hearings.len())
            }),
    ];
    // Step 4: secondary public deep-links only (link-out, no
    // scraping) + party/advocate fuzzy near-matches to suggest.
    let query = case.cnr.clone()
        .or_else(|| case.title.clone())
        .or_else(|| case_number_display(case))
        .unwrap_or_else(|| case.canonical_key.clone());
    let q = url_encode(&query);
    let mut links = vec![FallbackLink {
        label: "eCourts judgments search".into(),
        url: "https://judgments.ecourts.gov.in/pdfsearch/".into(),
        kind: "official".into(),
    }];
    if case.cnr.is_some() {
        links.push(FallbackLink {
            label: "District eCourts (CNR services)".into(),
            url: "https://districts.ecourts.gov.in/".into(),
            kind: "official".into(),
        });
    }
    if family == Some("supreme_court") {
        links.push(FallbackLink {
            label: "Supreme Court of India — case status (official)".into(),
            url: "https://www.sci.gov.in/".into(),
            kind: "official".into(),
        });
        links.push(FallbackLink {
            label: "e-SCR Supreme Court judgments (official)".into(),
            url: "https://scr.sci.gov.in/".into(),
            kind: "official".into(),
        });
    }
    if family == Some("tribunal") {
        if let Some((url, _)) = deep_link(case) {
            links.push(FallbackLink {
                label: "Tribunal orders search (official portal)".into(),
                url, kind: "official".into(),
            });
        }
    }
    links.push(FallbackLink {
        label: "Indian Kanoon judgment search".into(),
        url: format!("https://indiankanoon.org/search/?formInput={q}"),
        kind: "secondary".into(),
    });
    links.push(FallbackLink {
        label: "Google Scholar judgment search".into(),
        url: format!("https://scholar.google.com/scholar?q={q}"),
        kind: "secondary".into(),
    });
    let near_matches = state.court_cases.near_matches(case, 5).into_iter().map(|c| NearMatch {
        label: case_number_display(&c).unwrap_or_else(|| c.canonical_key.clone()),
        canonical_key: c.canonical_key,
        title: c.title,
        court_code: c.court_code,
    }).collect::<Vec<_>>();
    let mut secondary = step(4, "secondary_links", "Public judgment search (link-out)",
        "action",
        format!("Search \"{query}\" on these public sites — we link out only, \
                 nothing is scraped.{}",
            if near_matches.is_empty() { String::new() } else {
                format!(" {} similar case(s) in our records share a party/advocate.",
                    near_matches.len())
            }));
    secondary.links = links;
    secondary.near_matches = near_matches;
    out.push(secondary);
    let mut manual = step(5, "manual_import", "Import from the official portal yourself",
        "action",
        "Open the official portal, check the case, then import what it shows \
         (status, next date, hearings, orders).".into());
    if let Some((url, _)) = deep_link(case) {
        manual.links.push(FallbackLink {
            label: "Official portal".into(), url, kind: "official".into(),
        });
    }
    manual.action = Some("manual_import".into());
    out.push(manual);
    let mut stub = step(6, "tracked_stub", "Create a tracked case anyway",
        "action",
        "Add it to a Workspace now with sync watch on — you are alerted when \
         orders/status appear. Manual entry always works.".into());
    stub.action = Some("add_to_workspace".into());
    out.push(stub);
    out
}

pub(crate) fn sync_state_of(case: &CourtCase) -> &'static str {
    let now = chrono::Utc::now();
    if crate::court_sync::is_stale(case, now, crate::cases::ist_date(now)) {
        "stale"
    } else {
        "fresh"
    }
}

pub async fn detail(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(canonical_key): Path<String>,
) -> Result<Json<CaseDetail>, ApiError> {
    ensure_grouped(&state);
    let case = state
        .court_cases
        .get(&canonical_key)
        .ok_or_else(|| not_found("court case not found"))?;
    Ok(Json(build_detail(&state, &user, case, None, None)))
}

pub(crate) fn build_detail(
    state: &AppState,
    user: &legal_rag_auth::User,
    mut case: CourtCase,
    sync_state: Option<&str>,
    sync_reason: Option<String>,
) -> CaseDetail {
    let canonical_key = case.canonical_key.clone();
    let sync_state = sync_state.unwrap_or_else(|| sync_state_of(&case)).to_string();
    let private = is_private_viewer(state, user, &canonical_key);
    let final_order_found = has_final_order(&case);
    let mut case = visible_case(&case, private);
    // G4/G4b before documents/hearings are taken out of the case.
    let prefill = prefill_of(&case);
    let fallback = fallback_chain(state, &case);
    let orders: Vec<OrderView> = std::mem::take(&mut case.documents)
        .into_iter()
        .map(|d| OrderView {
            document_type: document_type_of(&d.source_uri).to_string(),
            source_url: crate::court_sync::public_https_url(&d.source_uri)
                .then(|| d.source_uri.clone()),
            order_type: order_type_of(&d).to_string(),
            private: !is_final_order(&d),
            title: d.title,
            order_date: d.order_date,
            content_hash: d.content_hash,
            doc_id: d.doc_id,
        })
        .collect();
    let hearing_history = std::mem::take(&mut case.hearings);
    // Linked matters: Space members only, no admin bypass. A link
    // whose matter/space the caller cannot see is omitted entirely.
    let roles = state.spaces.roles_for(&user.id);
    let links = state.court_cases.links_for(&canonical_key);
    let linked_matters: Vec<LinkedMatter> = links
        .iter()
        .filter_map(|link| {
            let matter = state.matters.get(&link.matter_id)?;
            let space_id = matter.space_id.clone()?;
            if !roles.contains_key(&space_id) {
                return None;
            }
            Some(LinkedMatter { matter_id: matter.id, title: matter.title, space_id: Some(space_id) })
        })
        .collect();
    // Aliases (GSTIN, ack numbers…) are visible only to members
    // of a linked Space or the user who imported/created them.
    let importer = ["imported_by", "created_by"]
        .iter()
        .any(|k| case.provenance.get(k).and_then(|v| v.as_str()) == Some(user.id.as_str()));
    if linked_matters.is_empty() && !importer {
        case.aliases.clear();
    }
    // Provenance shown without importer/creator user ids.
    let mut provenance = case.provenance.clone();
    if let Some(obj) = provenance.as_object_mut() {
        obj.remove("imported_by");
        obj.remove("created_by");
        obj.remove("summary_by");
        obj.remove("analysis_by");
    }
    case.provenance = provenance.clone();
    case.analysis = None; // served by the analysis endpoint
    let court_row = crate::court_registry::registry().court(&case.court_code);
    let (official_deep_link, kind) = match deep_link(&case) {
        Some((u, k)) => (Some(u), Some(k.to_string())),
        None => (None, None),
    };
    CaseDetail {
        identifier_schemes: court_row.map(|c| c.identifier_schemes.clone()).unwrap_or_default(),
        adapter_note: court_row.and_then(|c| c.adapter_note.clone()),
        provenance,
        official_deep_link,
        official_deep_link_kind: kind,
        last_synced_at: case.last_synced_at.clone(),
        case,
        orders,
        hearing_history,
        linked_matters,
        sync_state,
        sync_reason,
        prefill,
        fallback,
        final_order_found,
        private_orders_visible: private,
    }
}

// ------------------------------------------------------- Phase C lookup ---

#[derive(Deserialize)]
pub struct RelationInput {
    pub relation: String,
    pub case_key: String,
}

#[derive(Deserialize)]
pub struct LookupRequest {
    pub court: Option<String>,
    pub bench: Option<String>,
    pub case_type: Option<String>,
    pub number: Option<String>,
    pub year: Option<i64>,
    pub cnr: Option<String>,
    /// Phase F alias identifiers by scheme code (ack_number,
    /// gstin, arn, oio_number, old_case_number…).
    #[serde(default)]
    pub aliases: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub relations: Vec<RelationInput>,
}

/// Validate alias schemes against the court's adapter config and
/// relation kinds; unknown scheme/relation is a plain 400.
fn validate_aliases_relations(
    court: &str,
    aliases: &std::collections::BTreeMap<String, String>,
    relations: &[RelationInput],
) -> Result<Vec<crate::court_cases::CaseRelation>, ApiError> {
    let reg = crate::court_registry::registry();
    if let Some(row) = reg.court(court) {
        if !row.identifier_schemes.is_empty() {
            for scheme in aliases.keys() {
                if !row.identifier_schemes.iter().any(|s| &s.code == scheme) {
                    return Err(bad_request(format!(
                        "unknown identifier scheme {scheme} for {court}"
                    )));
                }
            }
        }
    }
    if aliases.len() > 16
        || aliases.iter().any(|(k, v)| k.len() > 64 || v.len() > 200)
    {
        return Err(bad_request("too many aliases".into()));
    }
    if relations.len() > 20 {
        return Err(bad_request("at most 20 relations".into()));
    }
    let mut out = Vec::new();
    for rel in relations {
        if !matches!(rel.relation.as_str(), "appeal_of" | "ia_of")
            || rel.case_key.trim().is_empty()
            || rel.case_key.len() > 300
        {
            return Err(bad_request(
                "relations must be appeal_of/ia_of with a case_key".into(),
            ));
        }
        out.push(crate::court_cases::CaseRelation {
            relation: rel.relation.clone(),
            case_key: rel.case_key.trim().to_string(),
        });
    }
    Ok(out)
}

/// DB-first lookup: hit+fresh returns as-is; hit stale or miss
/// (shell row, provenance user-lookup) attempts the public-route
/// delta and merges it; captcha/login/no-public-data returns
/// needs_manual with the official deep-link. Never solves captcha.
pub async fn lookup(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Json(body): Json<LookupRequest>,
) -> Result<Json<CaseDetail>, ApiError> {
    ensure_grouped(&state);
    if !crate::court_sync::lookup_limiter().allow_up_to(&user.id, 60) {
        return Err(legal_rag_common::Error::TooManyRequests(
            "lookup rate limit: 60 lookups per minute".into(),
        )
        .into());
    }
    let (case, note) = resolve_lookup(&state, &user, &body)?;
    let case = merge_corpus_on_demand(&state, case).await;
    let now = chrono::Utc::now();
    if !crate::court_sync::is_stale(&case, now, crate::cases::ist_date(now)) {
        return Ok(Json(build_detail(&state, &user, case, Some("fresh"), note)));
    }
    let (case, sync_state, reason) =
        attempt_public_delta(&state, case, Some(&user.id), false).await;
    let reason = match (note, reason) {
        (Some(n), Some(r)) => Some(format!("{n}; {r}")),
        (Some(n), None) => Some(n),
        (None, r) => r,
    };
    Ok(Json(build_detail(&state, &user, case, Some(sync_state), reason)))
}

/// Validate the selection against the registry and return the
/// existing case or a fresh shell row.
fn resolve_lookup(
    state: &AppState,
    user: &legal_rag_auth::User,
    body: &LookupRequest,
) -> Result<(CourtCase, Option<String>), ApiError> {
    let reg = crate::court_registry::registry();
    let cnr = body
        .cnr
        .as_ref()
        .map(|c| c.chars().filter(|ch| !ch.is_whitespace() && *ch != '-').collect::<String>().to_uppercase())
        .filter(|c| !c.is_empty());
    if let Some(cnr) = &cnr {
        let shape = cnr.is_ascii()
            && cnr.len() == 16
            && cnr[..4].chars().all(|c| c.is_ascii_alphabetic())
            && cnr[4..].chars().all(|c| c.is_ascii_digit());
        if !shape {
            return Err(bad_request("cnr must be 16 characters (4 letters + 12 digits)".into()));
        }
    }
    // A full messy citation in the number field
    // ("C.A. No.-001926-001926 - 2010") normalises to
    // type/number/year; explicit fields win over parsed ones.
    let parsed = body.number.as_deref()
        .and_then(crate::court_cases::parse_case_number_input);
    let year = body.year.or_else(|| parsed.as_ref().and_then(|(_, _, y)| *y));
    // Number/year/type validation (colon in a number would
    // forge canonical-key segments).
    let number = parsed.as_ref().map(|(_, n, _)| n.clone())
        .or_else(|| body.number.clone().filter(|n| !n.trim().is_empty()));
    if let Some(n) = &number {
        let n = n.trim();
        if n.len() > 12
            || !n.chars().all(|c| c.is_ascii_alphanumeric())
            || !n.chars().any(|c| c.is_ascii_digit())
        {
            return Err(bad_request(
                "case number must be short alphanumeric (no colon or symbols)".into(),
            ));
        }
    }
    if let Some(y) = year {
        if !(1900..=2100).contains(&y) {
            return Err(bad_request("case year must be between 1900 and 2100".into()));
        }
    }
    let case_type = body
        .case_type
        .as_deref()
        .map(crate::court_cases::normalize_case_type)
        .filter(|t| !t.is_empty())
        .or_else(|| parsed.as_ref().and_then(|(t, _, _)| t.clone()));
    let detected = cnr.as_deref().and_then(|c| reg.detect_cnr(c));
    // CNR vs explicit court/bench conflict is a 400, never a
    // silent pick-one.
    if let Some(d) = &detected {
        if let Some(c) = body.court.as_deref().filter(|c| !c.trim().is_empty()) {
            if c != d.court {
                return Err(bad_request(format!(
                    "CNR belongs to {} but court {c} was selected",
                    d.court
                )));
            }
        }
        if let (Some(b), Some(db)) =
            (body.bench.as_deref().filter(|b| !b.trim().is_empty()), &d.bench)
        {
            if b != db {
                return Err(bad_request(format!(
                    "CNR belongs to bench {db} but bench {b} was selected"
                )));
            }
        }
    }
    let court = body
        .court
        .clone()
        .filter(|c| !c.trim().is_empty())
        .or_else(|| detected.as_ref().map(|d| d.court.clone()));
    let mut bench = body
        .bench
        .clone()
        .filter(|b| !b.trim().is_empty())
        .or_else(|| detected.as_ref().and_then(|d| d.bench.clone()));
    let Some(court) = court else {
        return Err(bad_request(
            "select a court (or paste a recognised CNR) before lookup".into(),
        ));
    };
    if reg.court(&court).is_none() {
        return Err(bad_request(format!("unknown court: {court}")));
    }
    // Case type must exist in the registry for the selected
    // court (checked pre-alias-routing: IPAB types are IPAB's,
    // not the successor HC's), normalised the grouping way.
    if let Some(ty) = &case_type {
        let known = reg
            .case_types(Some(&court), bench.as_deref(), None, 10_000)
            .iter()
            .any(|t| crate::court_cases::normalize_case_type(&t.code) == *ty)
            || reg
                .case_types(Some(&court), None, None, 10_000)
                .iter()
                .any(|t| crate::court_cases::normalize_case_type(&t.code) == *ty);
        if !known {
            return Err(bad_request(format!(
                "case type {} is not registered for {court}",
                body.case_type.as_deref().unwrap_or_default()
            )));
        }
    }
    // Phase F legacy routing: IPAB (abolished 2021) lookups route
    // to the successor High Court IP Division; the IPAB number is
    // kept as a legacy alias on the case.
    let mut aliases = body.aliases.clone();
    let court = match reg.court(&court).and_then(|c| c.alias_of.clone()) {
        Some(successor) => {
            if let (Some(ty), Some(num), Some(year)) =
                (&body.case_type, &body.number, &body.year)
            {
                aliases.entry("legacy_case_number".to_string())
                    .or_insert_with(|| format!("{court} {ty} {num}/{year}"));
            }
            successor
        }
        None => court,
    };
    // Legacy alias scheme belongs to the old forum, not the
    // successor's scheme list — validate the rest against it.
    let mut to_validate = aliases.clone();
    to_validate.remove("legacy_case_number");
    let relations = validate_aliases_relations(&court, &to_validate, &body.relations)?;
    if let Some(bench) = &bench {
        let ok = reg
            .benches(&court)
            .is_some_and(|bs| bs.iter().any(|b| &b.code == bench));
        if !ok {
            return Err(bad_request(format!("bench {bench} is not a bench of {court}")));
        }
    }
    // Bench required when numbers repeat across benches; a
    // single-bench court defaults to its only bench. IPAB has
    // no bench and routes to single-bench HC-DELHI, so its case
    // types stay selectable with no bench step.
    let benches = reg.benches(&court).unwrap_or_default();
    if bench.is_none() && cnr.is_none() {
        if benches.len() > 1 {
            let candidates: Vec<&str> =
                benches.iter().take(10).map(|b| b.code.as_str()).collect();
            return Err(bad_request(format!(
                "select a bench for {court} ({} benches; e.g. {})",
                benches.len(),
                candidates.join(", ")
            )));
        }
        if benches.len() == 1 {
            bench = Some(benches[0].code.clone());
        }
    }
    if cnr.is_none() && (case_type.is_none() || number.is_none() || year.is_none()) {
        return Err(bad_request(
            "lookup needs a CNR or case type + number + year".into(),
        ));
    }
    // Alias/relation merge gate: linked case + not editor of
    // every linked Space = skip the merge with a note; the
    // lookup itself never fails for it.
    let apply = |state: &AppState, case: CourtCase| -> (CourtCase, Option<String>) {
        if aliases.is_empty() && relations.is_empty() {
            return (case, None);
        }
        if require_shared_write(state, user, &case.canonical_key).is_err() {
            return (
                case,
                Some(
                    "alias/relation not merged: case is linked to a workspace you cannot edit"
                        .to_string(),
                ),
            );
        }
        let mut case = case;
        let mut notes = Vec::new();
        if !aliases.is_empty() {
            if let Some((updated, conflicts)) =
                state.court_cases.set_aliases(&case.canonical_key, &aliases)
            {
                case = updated;
                if !conflicts.is_empty() {
                    notes.push(format!(
                        "alias {} already on record with a different value; kept existing",
                        conflicts.join(", ")
                    ));
                }
            }
        }
        if !relations.is_empty() {
            if let Some(updated) = state.court_cases.add_relations(&case.canonical_key, &relations) {
                case = updated;
            }
        }
        state.court_cases.note_actor(&case.canonical_key, &user.id);
        audit_shared(state, user, "Court case alias/relation merged", &case.canonical_key);
        let case = state.court_cases.get(&case.canonical_key).unwrap_or(case);
        (case, if notes.is_empty() { None } else { Some(notes.join("; ")) })
    };
    // Exact identity first; alias hit only when exact misses.
    let hits = state.court_cases.search(&SearchQuery {
        court: Some(court.clone()),
        bench: bench.clone(),
        case_type: case_type.clone(),
        number: number.clone(),
        year,
        cnr: cnr.clone(),
        limit: 1,
        ..Default::default()
    });
    if let Some(hit) = hits.into_iter().next() {
        return Ok(apply(state, hit));
    }
    for (scheme, value) in &aliases {
        if let Some(hit) = state.court_cases.find_by_alias(Some(&court), scheme, value) {
            return Ok(apply(state, hit));
        }
    }
    // New shell: rate-limited per user (shared-state pollution).
    if !crate::court_sync::shell_limiter().allow_up_to(&user.id, 20) {
        return Err(legal_rag_common::Error::TooManyRequests(
            "too many new case lookups this hour".into(),
        )
        .into());
    }
    let key = crate::court_cases::canonical_key(
        &court,
        bench.as_deref(),
        case_type.as_deref(),
        number.as_deref(),
        year,
        cnr.as_deref(),
    );
    let (shell, _) = state.court_cases.upsert_shell(CourtCase {
        canonical_key: key,
        court_code: court,
        bench_code: bench,
        case_type,
        case_number: number.map(|n| {
            let n = n.trim().trim_start_matches('0');
            if n.is_empty() { "0".to_string() } else { n.to_string() }
        }),
        case_year: year.or_else(|| cnr.as_ref().and_then(|c| c[12..16].parse().ok())),
        cnr,
        source: "user-lookup".to_string(),
        provenance: serde_json::json!({
            "grouped_from": "user-lookup", "created_by": user.id,
        }),
        ..Default::default()
    });
    Ok(apply(state, shell))
}

/// Attempt the public delta for a stale/miss case and merge it.
/// Returns (case, sync_state, reason).
pub(crate) async fn attempt_public_delta(
    state: &AppState,
    case: CourtCase,
    actor: Option<&str>,
    force_fetch: bool,
) -> (CourtCase, &'static str, Option<String>) {
    use crate::court_sync::{CourtSourceAdapter, FetchOutcome};
    // needs_manual backoff: don't refetch a captcha wall within
    // 24h (explicit manual refresh passes force_fetch).
    if !force_fetch && case.last_attempt_outcome.as_deref() == Some("needs_manual") {
        if let Some(t) = case
            .last_attempt_at
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        {
            if chrono::Utc::now()
                .signed_duration_since(t.with_timezone(&chrono::Utc))
                .num_hours()
                < 24
            {
                return (
                    case,
                    "needs_manual",
                    Some("official portal needs a manual check (recent attempt)".into()),
                );
            }
        }
    }
    let outcome = CourtSourceAdapter::PublicOrders.fetch_public(&case).await;
    let now = chrono::Utc::now();
    let at = now.to_rfc3339();
    match outcome {
        FetchOutcome::Delta(mut delta) => {
            delta.actor = actor.map(str::to_string);
            state.court_cases.apply_delta(
                &case.canonical_key,
                &delta,
                &at,
                &crate::cases::ist_date(now).format("%Y-%m-%d").to_string(),
            );
            state.court_cases.record_attempt(&case.canonical_key, &at, "fresh");
            let case = state.court_cases.get(&case.canonical_key).unwrap_or(case);
            (case, "fresh", None)
        }
        FetchOutcome::NeedsManual { reason, .. } => {
            state.court_cases.record_attempt(&case.canonical_key, &at, "needs_manual");
            let case = state.court_cases.get(&case.canonical_key).unwrap_or(case);
            (case, "needs_manual", Some(reason))
        }
        FetchOutcome::RateLimited => {
            state.court_cases.record_attempt(&case.canonical_key, &at, "rate_limited");
            (
                case,
                "stale",
                Some("public portal rate limit — try again shortly".into()),
            )
        }
    }
}

// ---------------------------------------------------- manual import ---

#[derive(Deserialize)]
pub struct ImportHearing {
    pub business_date: Option<String>,
    pub hearing_date: Option<String>,
    pub purpose: Option<String>,
    pub judge: Option<String>,
}

#[derive(Deserialize)]
pub struct ImportOrder {
    pub order_date: Option<String>,
    pub source_url: Option<String>,
    pub title: Option<String>,
    /// final | interim | daily; absent = classify, fail-closed.
    #[serde(default)]
    pub order_type: Option<String>,
}

#[derive(Deserialize)]
pub struct ImportRequest {
    /// Required: the official page the user checked (https,
    /// registry/gov host). Provenance is official-manual.
    pub source_url: String,
    pub status: Option<String>,
    pub next_hearing_date: Option<String>,
    #[serde(default)]
    pub hearings: Vec<ImportHearing>,
    #[serde(default)]
    pub orders: Vec<ImportOrder>,
    #[serde(default)]
    pub petitioners: Vec<String>,
    #[serde(default)]
    pub respondents: Vec<String>,
    /// Phase F alias identifiers + linked-case relations.
    #[serde(default)]
    pub aliases: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub relations: Vec<RelationInput>,
}

fn valid_date(field: &str, v: &Option<String>) -> Result<Option<String>, ApiError> {
    match v.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .map(|d| Some(d.format("%Y-%m-%d").to_string()))
            .map_err(|_| bad_request(format!("{field} must be a YYYY-MM-DD date"))),
    }
}

/// Structured manual import: the user checked the official portal
/// themselves. Editor/owner of EVERY linked Space when linked,
/// else any authenticated user (audited, importer id in
/// provenance). No admin bypass.
pub async fn import_manual(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(canonical_key): Path<String>,
    Json(body): Json<ImportRequest>,
) -> Result<Json<CaseDetail>, ApiError> {
    ensure_grouped(&state);
    if !crate::court_sync::import_limiter().allow_up_to(&user.id, 30) {
        return Err(legal_rag_common::Error::TooManyRequests(
            "import rate limit: 30 imports per minute".into(),
        )
        .into());
    }
    let case = state
        .court_cases
        .get(&canonical_key)
        .ok_or_else(|| not_found("court case not found"))?;
    require_shared_write(&state, &user, &canonical_key)?;
    if !crate::court_sync::official_https_url(&body.source_url) {
        return Err(bad_request(
            "source_url must be an https official court URL (registry or .gov.in/.nic.in host)".into(),
        ));
    }
    if body.hearings.len() > 200 || body.orders.len() > 200 {
        return Err(bad_request("at most 200 hearings and 200 orders per import".into()));
    }
    if body.petitioners.len() > 50 || body.respondents.len() > 50 {
        return Err(bad_request("at most 50 petitioners and 50 respondents per import".into()));
    }
    let cap_names = |names: Vec<String>| -> Vec<String> {
        names
            .into_iter()
            .map(|n| n.trim().chars().take(200).collect::<String>())
            .filter(|n| !n.is_empty())
            .collect()
    };
    let status = body.status.map(|s| s.trim().chars().take(200).collect::<String>())
        .filter(|s| !s.is_empty());
    let mut hearings = Vec::new();
    for h in &body.hearings {
        hearings.push(crate::court_cases::CaseHearing {
            business_date: valid_date("business_date", &h.business_date)?,
            hearing_date: valid_date("hearing_date", &h.hearing_date)?,
            purpose: h.purpose.clone().map(|p| p.trim().chars().take(300).collect()),
            judge: h.judge.clone().map(|j| j.trim().chars().take(200).collect()),
            cause_list_type: None,
        });
    }
    let mut orders = Vec::new();
    for o in &body.orders {
        let order_date = valid_date("order_date", &o.order_date)?;
        let source_uri = match o.source_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(u) => {
                if !crate::court_sync::official_https_url(u) {
                    return Err(bad_request(
                        "order source_url must be an https official court URL".into(),
                    ));
                }
                u.to_string()
            }
            None => body.source_url.clone(),
        };
        use sha2::{Digest, Sha256};
        let hash = format!(
            "{:x}",
            Sha256::digest(format!("{source_uri}|{}", order_date.as_deref().unwrap_or("")).as_bytes())
        );
        let title = o.title.clone().map(|t| t.trim().chars().take(300).collect::<String>());
        let order_type = crate::court_cases::classify_order_type(
            o.order_type.as_deref(), title.as_deref(), &source_uri);
        orders.push(crate::court_cases::CaseDocument {
            doc_id: None,
            source_uri,
            order_date,
            content_hash: hash,
            title,
            order_type: Some(order_type.to_string()),
        });
    }
    let delta = crate::court_sync::CaseDelta {
        source: "official-manual".to_string(),
        source_url: Some(body.source_url.clone()),
        status,
        next_hearing_date: valid_date("next_hearing_date", &body.next_hearing_date)?,
        hearings,
        orders,
        petitioners: cap_names(body.petitioners),
        respondents: cap_names(body.respondents),
        judges: vec![],
        actor: Some(user.id.clone()),
    };
    let relations = validate_aliases_relations(&case.court_code, &body.aliases, &body.relations)?;
    let now = chrono::Utc::now();
    let report = state.court_cases.apply_delta(
        &canonical_key,
        &delta,
        &now.to_rfc3339(),
        &crate::cases::ist_date(now).format("%Y-%m-%d").to_string(),
    );
    let mut note = report.filter(|r| r.corpus_skipped > 0).map(|r| format!(
        "{} non-final order(s) kept private to the linked workspace — \
         not added to the corpus (only final orders/judgments enter it)",
        r.corpus_skipped));
    if !body.aliases.is_empty() {
        if let Some((_, conflicts)) = state.court_cases.set_aliases(&canonical_key, &body.aliases) {
            if !conflicts.is_empty() {
                let alias_note = format!(
                    "alias {} already on record with a different value; kept existing",
                    conflicts.join(", "));
                note = Some(match note {
                    Some(n) => format!("{n}; {alias_note}"),
                    None => alias_note,
                });
            }
        }
    }
    if !relations.is_empty() {
        state.court_cases.add_relations(&canonical_key, &relations);
    }
    audit_shared(&state, &user, "Court case manual import", &canonical_key);
    let case = state.court_cases.get(&canonical_key).unwrap_or(case);
    Ok(Json(build_detail(&state, &user, case, Some("fresh"), note)))
}

// ------------------------------------------------------- matter link ---

#[derive(Deserialize)]
pub struct LinkRequest {
    pub canonical_key: String,
    /// Phase F linked-case relations recorded on the case.
    #[serde(default)]
    pub relations: Vec<RelationInput>,
}

fn audit_link(state: &AppState, user: &legal_rag_auth::User, matter: &crate::matters::Matter, title: &str, key: &str) {
    if let Err(e) = state.activity.record(
        crate::activity::ActivityEvent::new(&user.id, &user.email, "case", title, key, "", 0, 0)
            .with_matter(Some(matter.id.clone()))
            .with_space(matter.space_id.clone()),
    ) {
        tracing::error!(error = %e, "court-case link audit not persisted");
    }
}

/// POST /matters/{id}/court-case-link — Space editor/owner only
/// (require_case_write: viewer 403, non-member incl. admin 404).
pub async fn link_matter(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(matter_id): Path<String>,
    Json(body): Json<LinkRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    ensure_grouped(&state);
    let matter = state.matters.get(&matter_id).ok_or_else(|| not_found("brief not found"))?;
    crate::routes::matters::require_case_write(&state, &user, &matter)?;
    let case = state
        .court_cases
        .get(body.canonical_key.trim())
        .ok_or_else(|| not_found("court case not found"))?;
    let relations = validate_aliases_relations(
        &case.court_code, &std::collections::BTreeMap::new(), &body.relations)?;
    if !relations.is_empty() {
        // Relations are shared facts: editor of every already
        // linked Space too, not just this matter's.
        require_shared_write(&state, &user, &case.canonical_key)?;
        state.court_cases.add_relations(&case.canonical_key, &relations);
    }
    let link = state.court_cases.link(crate::court_cases::CaseLink {
        matter_id: matter.id.clone(),
        case_key: case.canonical_key.clone(),
        space_id: matter.space_id.clone(),
        created_by: Some(user.id.clone()),
    });
    audit_link(&state, &user, &matter, "Court case linked", &case.canonical_key);
    Ok(Json(serde_json::json!({
        "matter_id": link.matter_id, "canonical_key": link.case_key, "linked": true,
    })))
}

pub async fn unlink_matter(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(matter_id): Path<String>,
    Json(body): Json<LinkRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let matter = state.matters.get(&matter_id).ok_or_else(|| not_found("brief not found"))?;
    crate::routes::matters::require_case_write(&state, &user, &matter)?;
    let removed = state.court_cases.unlink(&matter.id, body.canonical_key.trim());
    if removed {
        audit_link(&state, &user, &matter, "Court case unlinked", body.canonical_key.trim());
    }
    Ok(Json(serde_json::json!({ "linked": false, "removed": removed })))
}

/// GET /matters/{id}/court-case-link — linked cases for a matter
/// the caller may read (Space member; no admin bypass).
pub async fn matter_links(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(matter_id): Path<String>,
) -> Result<Json<Vec<CaseDetail>>, ApiError> {
    ensure_grouped(&state);
    let matter = state.matters.get(&matter_id).ok_or_else(|| not_found("brief not found"))?;
    crate::routes::matters::require_case_read(&state, &user, &matter)?;
    let out = state
        .court_cases
        .links_for_matter(&matter.id)
        .into_iter()
        .filter_map(|l| state.court_cases.get(&l.case_key))
        .map(|case| build_detail(&state, &user, case, None, None))
        .collect();
    Ok(Json(out))
}

// ------------------------------------------- G4 add to workspace ---

#[derive(Serialize, Clone)]
pub struct DuplicateMatter {
    pub matter_id: String,
    pub title: String,
    pub space_id: String,
    /// canonical_link | cnr
    pub match_reason: String,
}

/// Duplicate canonical check inside one Space: a matter already
/// linked to this case, or carrying the same CNR. Other Spaces'
/// matters are never revealed (caller is gated to this Space).
fn duplicate_in_space(
    state: &AppState,
    case: &CourtCase,
    space_id: &str,
) -> Option<DuplicateMatter> {
    for link in state.court_cases.links_for(&case.canonical_key) {
        if let Some(m) = state.matters.get(&link.matter_id) {
            if m.space_id.as_deref() == Some(space_id) {
                return Some(DuplicateMatter {
                    matter_id: m.id, title: m.title,
                    space_id: space_id.to_string(),
                    match_reason: "canonical_link".into(),
                });
            }
        }
    }
    if let Some(cnr) = &case.cnr {
        for m in state.matters.list() {
            if m.space_id.as_deref() == Some(space_id)
                && m.cnr.as_deref().and_then(crate::matters::normalise_cnr).as_deref()
                    == Some(cnr.to_uppercase().as_str())
            {
                return Some(DuplicateMatter {
                    matter_id: m.id, title: m.title,
                    space_id: space_id.to_string(),
                    match_reason: "cnr".into(),
                });
            }
        }
    }
    None
}

/// Space editor gate with NO admin bypass (unlike filing a plain
/// brief): viewer 403, non-member incl. platform admin 404.
fn require_space_editor(
    state: &AppState,
    user: &legal_rag_auth::User,
    space_id: &str,
) -> Result<(), ApiError> {
    let space = state.spaces.get(space_id).ok_or_else(|| not_found("space not found"))?;
    match space.role_of(&user.id) {
        Some(role) if crate::spaces::role_can_edit(role) => Ok(()),
        Some(_) => Err(forbidden("your role in this space is read-only")),
        None => Err(not_found("space not found")),
    }
}

#[derive(Deserialize)]
pub struct WorkspaceCheckRequest {
    pub space_id: String,
}

/// POST /court-cases/{key}/workspace-check — duplicate canonical
/// check + prefill before adding (Space editor only).
pub async fn workspace_check(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(canonical_key): Path<String>,
    Json(body): Json<WorkspaceCheckRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    ensure_grouped(&state);
    let case = state.court_cases.get(&canonical_key)
        .ok_or_else(|| not_found("court case not found"))?;
    require_space_editor(&state, &user, body.space_id.trim())?;
    // Not linked yet: final-order view only, unless this Space
    // already holds the link (duplicate in this Space).
    let private = duplicate_in_space(&state, &case, body.space_id.trim()).is_some()
        && is_private_viewer(&state, &user, &canonical_key);
    let visible = visible_case(&case, private);
    Ok(Json(serde_json::json!({
        "duplicate": duplicate_in_space(&state, &case, body.space_id.trim()),
        "prefill": prefill_of(&visible),
        "fallback": fallback_chain(&state, &visible),
        "final_order_found": has_final_order(&case),
    })))
}

#[derive(Deserialize)]
pub struct AddToWorkspaceRequest {
    pub space_id: Option<String>,
    pub new_space_name: Option<String>,
    /// Import into this existing matter instead of creating one.
    pub matter_id: Option<String>,
    pub title: Option<String>,
    pub client: Option<String>,
}

/// POST /court-cases/{key}/add-to-workspace — create (in a chosen
/// or new Space) or import into an existing matter: prefill empty
/// case fields, parties, orders provenance in notes (corpus docs
/// are linked, never copied into the Vault), next hearing as a
/// pending PROPOSAL (never silent), link = sync watch on.
/// Duplicate canonical in the Space creates nothing. Receipt
/// lists imported / skipped / needs-confirm.
pub async fn add_to_workspace(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(canonical_key): Path<String>,
    Json(body): Json<AddToWorkspaceRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    ensure_grouped(&state);
    let case = state.court_cases.get(&canonical_key)
        .ok_or_else(|| not_found("court case not found"))?;
    let prefill = prefill_of(&case);
    let clean = |v: &Option<String>| v.as_deref().map(str::trim)
        .filter(|s| !s.is_empty()).map(str::to_string);
    let mut imported: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut needs_confirm: Vec<String> = Vec::new();

    // Resolve target matter (existing / new in Space / new Space).
    let (matter, created) = if let Some(matter_id) = clean(&body.matter_id) {
        let matter = state.matters.get(&matter_id)
            .ok_or_else(|| not_found("brief not found"))?;
        crate::routes::matters::require_case_write(&state, &user, &matter)?;
        (matter, false)
    } else {
        let space_id = if let Some(name) = clean(&body.new_space_name) {
            state.spaces.create(&name, &user.id, &user.email)
                .map_err(crate::error::storage)?.id
        } else if let Some(space_id) = clean(&body.space_id) {
            require_space_editor(&state, &user, &space_id)?;
            if let Some(dup) = duplicate_in_space(&state, &case, &space_id) {
                return Ok(Json(serde_json::json!({
                    "status": "duplicate",
                    "matter_id": dup.matter_id, "space_id": space_id,
                    "title": dup.title, "canonical_key": case.canonical_key,
                    "sync_watch": true, "stub": prefill.stub,
                    "duplicate": dup,
                    "imported": [],
                    "skipped": ["already in this Space — nothing created"],
                    "needs_confirm": ["open the existing workspace, or import into it"],
                    "prefill": prefill,
                })));
            }
            space_id
        } else {
            return Err(bad_request(
                "choose a Space, name a new Space, or pick an existing workspace".into()));
        };
        let title = clean(&body.title)
            .or_else(|| prefill.title.clone())
            .or_else(|| prefill.case_number.clone())
            .unwrap_or_else(|| case.canonical_key.clone());
        let matter = state.matters.create(
            &title,
            clean(&body.client).as_deref().unwrap_or(""),
            prefill.case_type.as_deref().unwrap_or("Case"),
            "",
            &user.email,
            Some(space_id),
        ).map_err(crate::error::storage)?;
        imported.push("workspace created".into());
        (matter, true)
    };
    let space_id = matter.space_id.clone().unwrap_or_default();

    // Prefill empty case fields only; filled fields are kept.
    let mut fields = crate::matters::CaseFieldUpdate::default();
    let mut fill = |label: &str, current: &Option<String>, value: Option<String>,
                    set: &mut dyn FnMut(String)| {
        match (current.as_deref().map(str::trim).filter(|s| !s.is_empty()), value) {
            (None, Some(v)) => { set(v); imported.push(label.to_string()); }
            (Some(_), Some(_)) => skipped.push(format!("{label} (already set)")),
            (_, None) => skipped.push(format!("{label} (not on record)")),
        }
    };
    fill("case number", &matter.case_number, prefill.case_number.clone(),
        &mut |v| fields.case_number = Some(Some(v)));
    fill("CNR", &matter.cnr, prefill.cnr.clone(),
        &mut |v| fields.cnr = Some(Some(v)));
    fill("court", &matter.court,
        Some(prefill.court_label.clone().unwrap_or_else(|| prefill.court_code.clone())),
        &mut |v| fields.court = Some(Some(v)));
    fill("bench", &matter.bench,
        prefill.bench_label.clone().or_else(|| prefill.bench_code.clone()),
        &mut |v| fields.bench = Some(Some(v)));
    fill("case type", &matter.case_type, prefill.case_type.clone(),
        &mut |v| fields.case_type = Some(Some(v)));
    fill("stage/status", &matter.stage, prefill.status.clone(),
        &mut |v| fields.stage = Some(Some(v)));
    let date_dt = |s: &Option<String>| s.as_deref()
        .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .map(|d| d.and_hms_opt(0, 0, 0).unwrap().and_utc());
    if matter.filing_date.is_none() {
        if let Some(dt) = date_dt(&prefill.filing_date) {
            fields.filing_date = Some(Some(dt));
            imported.push("filing date".into());
        } else { skipped.push("filing date (not on record)".into()); }
    }
    if matter.last_order_date.is_none() {
        if let Some(dt) = date_dt(&prefill.last_order_date) {
            fields.last_order_date = Some(Some(dt));
            imported.push("last order date".into());
        }
    }

    // Orders provenance + advocates/judges in notes (once). Corpus
    // documents stay linked via the court case — never Vault copies.
    let mut notes = matter.notes.clone();
    let note = |line: String, notes: &mut String| {
        if !notes.contains(&line) {
            if !notes.trim().is_empty() { notes.push('\n'); }
            notes.push_str(&line);
        }
    };
    note(format!(
        "Court research import: {} · {} · {} order(s) on record (linked, not copied).",
        prefill.provenance_label, case.canonical_key, prefill.orders_count), &mut notes);
    if prefill.orders_count > 0 {
        imported.push(format!("orders provenance ({} order(s) linked)", prefill.orders_count));
    } else {
        skipped.push("orders (none on record yet)".into());
    }
    if !prefill.advocates.is_empty() {
        note(format!("Advocates on record: {} (side not recorded).",
            prefill.advocates.join(", ")), &mut notes);
        needs_confirm.push(format!(
            "advocates {} — assign each to a party (side not on record)",
            prefill.advocates.join(", ")));
    } else {
        skipped.push("advocates (not on record)".into());
    }
    if !prefill.judges.is_empty() {
        note(format!("Judges on record: {}.", prefill.judges.join(", ")), &mut notes);
        imported.push("judges (in notes)".into());
    }
    let notes_changed = notes != matter.notes;
    if !fields.is_empty() || notes_changed {
        state.matters.update(&matter.id, None, None, None, None,
            notes_changed.then_some(notes), None, fields)
            .map_err(crate::error::storage)?;
    }

    // Parties, deduped by name+role.
    let existing = state.cases.list_parties(&matter.id);
    let mut seen_parties: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    let mut parties_added = 0usize;
    for (names, role) in [(&prefill.petitioners, "petitioner"),
                          (&prefill.respondents, "respondent")] {
        for name in names {
            let dup = existing.iter().any(|p| p.role == role
                && p.name.trim().eq_ignore_ascii_case(name.trim()))
                || !seen_parties.insert(
                    (role.to_string(), name.trim().to_lowercase()));
            if dup { continue; }
            let now = chrono::Utc::now();
            state.cases.upsert_party(crate::cases::Party {
                id: String::new(), matter_id: matter.id.clone(),
                space_id: space_id.clone(), name: name.clone(),
                role: role.to_string(), advocate: None, contact: None,
                created_by: user.id.clone(), created_at: now, updated_at: now,
            }).map_err(crate::error::storage)?;
            parties_added += 1;
        }
    }
    if parties_added > 0 {
        imported.push(format!("parties ({parties_added})"));
    } else if prefill.petitioners.is_empty() && prefill.respondents.is_empty() {
        skipped.push("parties (not on record)".into());
    } else {
        skipped.push("parties (already present)".into());
    }

    // Sync watch on = the link the daily sync + alerts run from.
    let already_linked = state.court_cases.links_for(&case.canonical_key)
        .iter().any(|l| l.matter_id == matter.id);
    state.court_cases.link(crate::court_cases::CaseLink {
        matter_id: matter.id.clone(),
        case_key: case.canonical_key.clone(),
        space_id: matter.space_id.clone(),
        created_by: Some(user.id.clone()),
    });
    if already_linked {
        skipped.push("sync watch (already on)".into());
    } else {
        imported.push("sync watch on".into());
    }

    // Next hearing: proposal only, never a silent calendar write.
    let today = crate::cases::ist_date(chrono::Utc::now());
    match &prefill.next_hearing_date {
        Some(date) if date.as_str() >= today.format("%Y-%m-%d").to_string().as_str() => {
            let hearing_exists = state.cases.list_hearings(&matter.id).iter()
                .any(|h| crate::cases::ist_date(h.hearing_at).format("%Y-%m-%d").to_string() == *date);
            if hearing_exists {
                skipped.push(format!("next hearing {date} (already on calendar)"));
            } else if state.court_cases.add_proposal(crate::court_cases::HearingProposalRecord {
                id: legal_rag_common::new_id(),
                matter_id: matter.id.clone(),
                space_id: matter.space_id.clone(),
                case_key: case.canonical_key.clone(),
                proposed_date: date.clone(),
                source: case.source.clone(),
                status: "pending".into(),
                hearing_id: None,
                created_at: chrono::Utc::now().to_rfc3339(),
            }) {
                needs_confirm.push(format!(
                    "next hearing {date} — confirm the proposal to add it to the calendar"));
            } else {
                skipped.push(format!("next hearing {date} (proposal already pending)"));
            }
        }
        Some(date) => skipped.push(format!("next hearing {date} (past)")),
        None => skipped.push("next hearing (not on record)".into()),
    }
    if prefill.stub {
        needs_confirm.push(
            "tracked stub — details will fill in as sync/import finds them; \
             manual entry always works".into());
    }
    audit_link(&state, &user, &matter, "Court case added to workspace", &case.canonical_key);
    Ok(Json(serde_json::json!({
        "status": if created { "created" } else { "updated" },
        "matter_id": matter.id, "space_id": space_id,
        "title": matter.title, "canonical_key": case.canonical_key,
        "sync_watch": true, "stub": prefill.stub, "duplicate": null,
        "imported": imported, "skipped": skipped,
        "needs_confirm": needs_confirm, "prefill": prefill,
    })))
}

// ------------------------------------------------- Phase E summary ---

/// Competitor-shaped analysis: summary/headnote/key_facts with
/// order/chunk citations, generated-at, model label and method
/// (llm | extractive — extractive is labelled, never fake AI).
#[derive(Serialize)]
pub struct CaseAnalysis {
    pub canonical_key: String,
    pub summary: String,
    pub headnote: Option<String>,
    pub key_facts: Vec<String>,
    pub citations: Vec<crate::court_cases::SummaryCitation>,
    pub generated_at: Option<String>,
    /// Model label; null for the extractive fallback.
    pub model: Option<String>,
    pub method: String,
    /// True when served from cache (latest-order hash unchanged).
    pub cached: bool,
    pub latest_order_hash: Option<String>,
    /// ready | insufficient_data (existing case, no order text yet)
    pub status: String,
    /// Fallback steps when insufficient_data; empty when ready.
    pub fallback: Vec<FallbackStep>,
    pub final_order_found: bool,
    /// Summary used interim orders (private linked view only).
    pub includes_interim: bool,
}

/// Cached summary for this viewer: global viewers only ever get
/// a final-order summary; private linked viewers may get one
/// that includes interim orders, labelled includes_interim.
fn analysis_of_for(case: &CourtCase, cached: bool, private: bool) -> Option<CaseAnalysis> {
    if !private && !summary_is_global(case) {
        return None;
    }
    Some(CaseAnalysis {
        canonical_key: case.canonical_key.clone(),
        summary: case.summary.clone()?,
        headnote: case.headnote.clone(),
        key_facts: case.key_facts.clone(),
        citations: case.summary_citations.clone(),
        generated_at: case.summary_generated_at.clone(),
        model: case.summary_model.clone(),
        method: case.summary_method.clone().unwrap_or_else(|| "extractive".into()),
        cached,
        latest_order_hash: crate::court_cases::summary_orders_hash_for(case, private),
        status: "ready".to_string(),
        fallback: vec![],
        final_order_found: has_final_order(case),
        includes_interim: summary_includes_interim(case),
    })
}

/// Existing case with no summary/order text: 200 labelled
/// insufficient_data + fallback steps, never a bare 404.
fn insufficient_summary_for(state: &AppState, case: &CourtCase, private: bool) -> CaseAnalysis {
    let visible = visible_case(case, private);
    CaseAnalysis {
        canonical_key: case.canonical_key.clone(),
        summary: if !private && !has_final_order(case) && !case.documents.is_empty() {
            "Final order not found — no final order/judgment on record yet, \
             so there is no public summary. Interim orders, if any, stay \
             private to the workspace that added this case.".to_string()
        } else {
        "Not enough data yet: no order text on record for this case.                   Sync, import an order from the official portal, or add it to a                   Workspace with sync watch — the summary generates once an order lands."
            .to_string()
        },
        headnote: None,
        key_facts: vec![],
        citations: vec![],
        generated_at: None,
        model: None,
        method: "none".to_string(),
        cached: false,
        latest_order_hash: crate::court_cases::summary_orders_hash_for(case, private),
        status: "insufficient_data".to_string(),
        fallback: fallback_chain(state, &visible),
        final_order_found: has_final_order(case),
        includes_interim: false,
    }
}

/// GET /court-cases/{key}/summary — cached analysis, or 200
/// insufficient_data for an existing stub; 404 only unknown key.
pub async fn get_summary(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(canonical_key): Path<String>,
) -> Result<Json<CaseAnalysis>, ApiError> {
    ensure_grouped(&state);
    let case = state
        .court_cases
        .get(&canonical_key)
        .ok_or_else(|| not_found("court case not found"))?;
    let case = merge_corpus_on_demand(&state, case).await;
    let private = is_private_viewer(&state, &user, &canonical_key);
    Ok(Json(analysis_of_for(&case, true, private)
        .unwrap_or_else(|| insufficient_summary_for(&state, &case, private))))
}

#[derive(Deserialize, Default)]
pub struct SummaryRequest {
    #[serde(default)]
    pub force: bool,
}

/// POST /court-cases/{key}/summary — generate from the latest
/// orders' chunk text via the configured LLM (quota/usage counted
/// like the order proposal), cached by latest-order hash;
/// regenerate only when the hash changed or force=true. No LLM
/// configured (or an unusable answer) = labelled extractive
/// fallback from the latest order text.
pub async fn generate_summary(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(canonical_key): Path<String>,
    body: Option<Json<SummaryRequest>>,
) -> Result<Json<CaseAnalysis>, ApiError> {
    ensure_grouped(&state);
    let case = state
        .court_cases
        .get(&canonical_key)
        .ok_or_else(|| not_found("court case not found"))?;
    let case = merge_corpus_on_demand(&state, case).await;
    let force = body.map(|Json(b)| b.force).unwrap_or(false);
    if force {
        // Forced regen rewrites shared facts + burns quota:
        // editor of every linked Space. The per-user+case rate
        // limit is checked at generation time (after quota, so
        // a quota refusal is a 402, not a 429).
        require_shared_write(&state, &user, &canonical_key)?;
    }
    let check_force_limit = |user: &legal_rag_auth::User| {
        if force
            && !crate::court_sync::summary_force_limiter()
                .allow(&format!("{}:{canonical_key}", user.id))
        {
            return Err(legal_rag_common::Error::TooManyRequests(
                "summary force rate limit: one forced regeneration per minute per case".into(),
            )
            .into());
        }
        Ok::<(), ApiError>(())
    };
    let private = is_private_viewer(&state, &user, &canonical_key);
    let hash = crate::court_cases::summary_orders_hash_for(&case, private);
    if !force {
        if let (Some(h), Some(cached)) = (&hash, analysis_of_for(&case, true, private)) {
            if case.summary_hash.as_deref() == Some(h.as_str()) {
                return Ok(Json(cached));
            }
        }
    }
    // Latest orders with corpus text first (manual-import orders
    // carry no doc_id/text until ingest lands them) — the same
    // set the cache hash covers.
    let docs = crate::court_cases::summary_orders_for(&case, private);
    let mut texts: Vec<(crate::court_cases::SummaryCitation, String)> = Vec::new();
    for doc in docs {
        let doc_id = doc.doc_id.clone().unwrap();
        let text = state.rag.document_text(&doc_id, 8_000).await.unwrap_or_default();
        if text.trim().is_empty() {
            continue;
        }
        let chunk_ids = state
            .rag
            .doc_info(&doc_id)
            .map(|d| d.chunk_ids.into_iter().take(8).collect())
            .unwrap_or_default();
        texts.push((
            crate::court_cases::SummaryCitation {
                doc_id: Some(doc_id),
                chunk_ids,
                order_date: doc.order_date.clone(),
                title: doc.title.clone(),
            },
            text,
        ));
    }
    if texts.is_empty() {
        return Ok(Json(insufficient_summary_for(&state, &case, private)));
    }
    let citations: Vec<_> = texts.iter().map(|(c, _)| c.clone()).collect();
    let (summary, headnote, key_facts, model, method) = if state.dyn_llm.is_some() {
        // Quota check + LLM call + usage charge under one lock,
        // so concurrent generations cannot all pass the quota
        // check before any of them is charged.
        let _llm_guard = llm_lock().lock().await;
        // Metered like the order proposal: quota first, usage
        // charged whether or not the answer is used.
        crate::routes::billing::ensure_quota(&state, &user.id)?;
        check_force_limit(&user)?;
        let scope = legal_rag_rag::usage::new_scope();
        let joined = texts
            .iter()
            .map(|(c, t)| {
                format!(
                    "[Order {}]\n{}",
                    c.order_date.as_deref().unwrap_or("undated"),
                    crate::routes::order_proposal::order_excerpt(t)
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let llm_result = legal_rag_rag::usage::scope_usage(scope.clone(), async {
            let system = "You summarise Indian court orders for a lawyer. Reply with one JSON \
                object only: {\"summary\": string, \"headnote\": string, \"key_facts\": [string]}. \
                Ground every statement in the order text given; do not invent facts, dates or \
                outcomes. If the orders only adjourn the matter, say so.";
            let raw = state.llm_uncached.complete_json(system, &joined).await.ok()?;
            crate::court_summary::parse_llm_summary(&raw)
        })
        .await;
        let totals = scope.lock().map(|t| *t).unwrap_or_default();
        if let Err(e) = state.billing.add_usage(&user.id, &totals) {
            tracing::error!(error = %e, "usage not persisted");
        }
        match llm_result {
            Some((s, h, f)) => (
                s,
                h,
                f,
                state.dyn_llm.as_ref().map(|d| d.model()),
                "llm",
            ),
            None => {
                let (s, h, f) = crate::court_summary::extractive_summary(&visible_case(&case, private), &texts[0].1);
                (s, h, f, None, "extractive")
            }
        }
    } else {
        check_force_limit(&user)?;
        let (s, h, f) = crate::court_summary::extractive_summary(&visible_case(&case, private), &texts[0].1);
        (s, h, f, None, "extractive")
    };
    let now = chrono::Utc::now().to_rfc3339();
    // Extractive fallback never replaces an LLM summary: serve
    // the cached LLM analysis instead of writing over it.
    if method == "extractive" && case.summary_method.as_deref() == Some("llm") {
        if let Some(cached) = analysis_of_for(&case, true, private) {
            return Ok(Json(cached));
        }
    }
    let updated = state
        .court_cases
        .set_summary(
            &canonical_key,
            summary,
            headnote,
            key_facts,
            hash.unwrap_or_default(),
            model,
            method,
            citations,
            &now,
        )
        .ok_or_else(|| not_found("court case not found"))?;
    // G5: order text is the richest classifier input we have.
    // Global facets from final-order text only, even when a
    // private summary used interim orders.
    let final_texts: Vec<String> = texts.iter()
        .filter(|(c, _)| case.documents.iter().any(|d| {
            is_final_order(d) && d.doc_id == c.doc_id
        }))
        .map(|(_, t)| t.clone()).collect();
    let (area, precedent) = crate::court_summary::classify_case_facets(&case, &final_texts);
    state.court_cases.set_facets(&canonical_key, area, precedent);
    if force {
        state.court_cases.note_provenance(&canonical_key, "summary_by", &user.id);
        audit_shared(&state, &user, "Court case summary regenerated", &canonical_key);
    }
    Ok(Json(analysis_of_for(&updated, false, private).unwrap()))
}


// ------------------------------------------- G5 whole-case + coverage ---

/// Whole-case analysis response: stored sections/citations/
/// document lists + whether served from cache.
#[derive(Serialize)]
pub struct WholeCaseAnalysisResponse {
    #[serde(flatten)]
    pub analysis: crate::court_cases::WholeCaseAnalysis,
    pub cached: bool,
    pub latest_order_hash: Option<String>,
    pub final_order_found: bool,
    pub includes_interim: bool,
    /// ready | insufficient_data (final order not found, global view)
    pub status_label: String,
}

fn whole_analysis_of_for(
    case: &CourtCase, cached: bool, private: bool,
) -> Option<WholeCaseAnalysisResponse> {
    if !private && !analysis_is_global(case) {
        return None;
    }
    let analysis = case.analysis.clone()?;
    let includes_interim = analysis.citations.iter().any(|c| {
        !case.documents.iter().any(|d| {
            is_final_order(d) && c.doc_id.is_some() && d.doc_id == c.doc_id
        })
    });
    Some(WholeCaseAnalysisResponse {
        analysis,
        cached,
        latest_order_hash: crate::court_cases::summary_orders_hash_for(case, private),
        final_order_found: has_final_order(case),
        includes_interim,
        status_label: "ready".to_string(),
    })
}

/// Global view of an interim-only case: labelled stub, no
/// interim sections/citations/document titles.
fn insufficient_analysis(_case: &CourtCase) -> WholeCaseAnalysisResponse {
    WholeCaseAnalysisResponse {
        analysis: crate::court_cases::WholeCaseAnalysis {
            procedural_history: "Final order not found — no final order/judgment \
                on record yet, so there is no public analysis. Interim orders, \
                if any, stay private to the workspace that added this case.".into(),
            issues: vec![], arguments: vec![], orders: vec![],
            status: "insufficient_data".into(), next_steps: vec![],
            citations: vec![], documents_included: vec![],
            documents_unavailable: vec![], generated_at: None,
            model: None, method: "none".into(), hash: String::new(),
            order_count: 0, incremental: false, new_orders: 0,
        },
        cached: false,
        latest_order_hash: None,
        final_order_found: false,
        includes_interim: false,
        status_label: "insufficient_data".to_string(),
    }
}

/// GET /court-cases/{key}/analysis — cached whole-case analysis or 404.
pub async fn get_analysis(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(canonical_key): Path<String>,
) -> Result<Json<WholeCaseAnalysisResponse>, ApiError> {
    ensure_grouped(&state);
    let case = state
        .court_cases
        .get(&canonical_key)
        .ok_or_else(|| not_found("court case not found"))?;
    let private = is_private_viewer(&state, &user, &canonical_key);
    if let Some(a) = whole_analysis_of_for(&case, true, private) {
        return Ok(Json(a));
    }
    if !private && !has_final_order(&case) && !case.documents.is_empty() {
        return Ok(Json(insufficient_analysis(&case)));
    }
    Err(not_found("no whole-case analysis generated yet"))
}

/// POST /court-cases/{key}/analysis — consolidated whole-case
/// analysis extending the summary: procedural history, issues,
/// arguments, orders (each citing order date + doc id), status,
/// next steps; documents included/unavailable listed with
/// reasons. Cached by latest-order hash + order count; a
/// regenerate after new orders is incremental (previous analysis
/// + only the new orders go to the LLM). LLM via the existing
/// route, quota/usage counted like the summary; no LLM or an
/// unusable answer = labelled extractive fallback.
pub async fn generate_analysis(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(canonical_key): Path<String>,
    body: Option<Json<SummaryRequest>>,
) -> Result<Json<WholeCaseAnalysisResponse>, ApiError> {
    ensure_grouped(&state);
    let case = state
        .court_cases
        .get(&canonical_key)
        .ok_or_else(|| not_found("court case not found"))?;
    let force = body.map(|Json(b)| b.force).unwrap_or(false);
    if force {
        require_shared_write(&state, &user, &canonical_key)?;
    }
    let check_force_limit = |user: &legal_rag_auth::User| {
        if force
            && !crate::court_sync::summary_force_limiter()
                .allow(&format!("analysis:{}:{canonical_key}", user.id))
        {
            return Err(legal_rag_common::Error::TooManyRequests(
                "analysis force rate limit: one forced regeneration per minute per case".into(),
            )
            .into());
        }
        Ok::<(), ApiError>(())
    };
    let private = is_private_viewer(&state, &user, &canonical_key);
    let cache_key = crate::court_cases::analysis_cache_key_for(&case, private);
    if !force {
        if let Some(cached) = whole_analysis_of_for(&case, true, private) {
            if cached.analysis.hash == cache_key {
                return Ok(Json(cached));
            }
        }
    }
    if !private && !has_final_order(&case) && !case.documents.is_empty() {
        return Ok(Json(insufficient_analysis(&case)));
    }
    if case.documents.is_empty() && case.hearings.is_empty() && case.status.is_none() {
        return Err(bad_request(
            "nothing to analyse yet — sync or import an order/status first".into(),
        ));
    }
    // Included: 20 most recent orders with corpus text that
    // actually returns text. Everything else is listed
    // unavailable with its reason — never silently dropped.
    let selected: std::collections::HashSet<String> =
        crate::court_cases::analysis_orders_for(&case, private)
            .iter().map(|d| d.content_hash.clone()).collect();
    let mut texts: Vec<(crate::court_cases::SummaryCitation, String)> = Vec::new();
    let mut unavailable: Vec<crate::court_cases::AnalysisDocument> = Vec::new();
    // Global analysis lists final orders only; interim titles
    // never appear even as "unavailable".
    let visible_docs: Vec<_> = case.documents.iter()
        .filter(|d| private || is_final_order(d)).collect();
    for doc in visible_docs {
        let listed = |reason: &str| crate::court_cases::AnalysisDocument {
            doc_id: doc.doc_id.clone(),
            order_date: doc.order_date.clone(),
            title: doc.title.clone(),
            reason: Some(reason.to_string()),
        };
        match &doc.doc_id {
            None => unavailable.push(listed(
                "no document text on record (order known, not ingested yet)")),
            Some(doc_id) if !selected.contains(&doc.content_hash) => {
                unavailable.push(listed(
                    "older order beyond the 20 most recent with text"))
            }
            Some(doc_id) => {
                let text = state.rag.document_text(doc_id, 8_000).await.unwrap_or_default();
                if text.trim().is_empty() {
                    unavailable.push(listed("document text empty in our corpus"));
                } else {
                    let chunk_ids = state
                        .rag
                        .doc_info(doc_id)
                        .map(|d| d.chunk_ids.into_iter().take(8).collect())
                        .unwrap_or_default();
                    texts.push((
                        crate::court_cases::SummaryCitation {
                            doc_id: Some(doc_id.clone()),
                            chunk_ids,
                            order_date: doc.order_date.clone(),
                            title: doc.title.clone(),
                        },
                        text,
                    ));
                }
            }
        }
    }
    texts.sort_by(|a, b| a.0.order_date.cmp(&b.0.order_date));
    let citations: Vec<_> = texts.iter().map(|(c, _)| c.clone()).collect();
    let included: Vec<_> = citations.iter().map(|c| {
        crate::court_cases::AnalysisDocument {
            doc_id: c.doc_id.clone(),
            order_date: c.order_date.clone(),
            title: c.title.clone(),
            reason: None,
        }
    }).collect();
    // Incremental: previous analysis + only orders not cited before.
    let previous = if private || analysis_is_global(&case) {
        case.analysis.clone()
    } else {
        None
    };
    let previously_cited: std::collections::HashSet<&str> = previous
        .as_ref()
        .map(|a| a.citations.iter().filter_map(|c| c.doc_id.as_deref()).collect())
        .unwrap_or_default();
    let new_texts: Vec<_> = texts.iter()
        .filter(|(c, _)| !c.doc_id.as_deref().is_some_and(|id| previously_cited.contains(id)))
        .cloned()
        .collect();
    let new_orders = new_texts.len();
    let incremental = previous.is_some() && new_orders > 0 && new_orders < texts.len();

    let (sections, model, method) = if state.dyn_llm.is_some() && !texts.is_empty() {
        let _llm_guard = llm_lock().lock().await;
        crate::routes::billing::ensure_quota(&state, &user.id)?;
        check_force_limit(&user)?;
        let order_block = |rows: &[(crate::court_cases::SummaryCitation, String)]| {
            rows.iter().map(|(c, t)| format!(
                "[Order {} · doc {}]\n{}",
                c.order_date.as_deref().unwrap_or("undated"),
                c.doc_id.as_deref().unwrap_or("no doc id"),
                crate::routes::order_proposal::order_excerpt(t),
            )).collect::<Vec<_>>().join("\n\n")
        };
        let joined = if incremental {
            let prev = previous.as_ref().unwrap();
            format!(
                "Previous whole-case analysis (update it, do not restart):\n\
                 Procedural history: {}\nIssues: {}\nArguments: {}\nOrders: {}\n\
                 Status: {}\nNext steps: {}\n\nNew orders since then:\n{}",
                prev.procedural_history,
                prev.issues.join("; "),
                prev.arguments.join("; "),
                prev.orders.join("; "),
                prev.status,
                prev.next_steps.join("; "),
                order_block(&new_texts),
            )
        } else {
            order_block(&texts)
        };
        let scope = legal_rag_rag::usage::new_scope();
        let llm_result = legal_rag_rag::usage::scope_usage(scope.clone(), async {
            let system = "You analyse a whole Indian court case for a lawyer from its orders. \
                Reply with one JSON object only: {\"procedural_history\": string, \
                \"issues\": [string], \"arguments\": [string], \"orders\": [string], \
                \"status\": string, \"next_steps\": [string]}. Ground every statement in \
                the order text given; do not invent facts, dates or outcomes. In orders, \
                one line per order citing its order date and doc id exactly as labelled. \
                If a section has no basis in the orders, say so in that section.";
            let raw = state.llm_uncached.complete_json(system, &joined).await.ok()?;
            crate::court_summary::parse_llm_analysis(&raw)
        })
        .await;
        let totals = scope.lock().map(|t| *t).unwrap_or_default();
        if let Err(e) = state.billing.add_usage(&user.id, &totals) {
            tracing::error!(error = %e, "usage not persisted");
        }
        match llm_result {
            Some(sections) => {
                (sections, state.dyn_llm.as_ref().map(|d| d.model()), "llm")
            }
            None => (crate::court_summary::extractive_analysis(&visible_case(&case, private), &texts), None, "extractive"),
        }
    } else {
        check_force_limit(&user)?;
        (crate::court_summary::extractive_analysis(&visible_case(&case, private), &texts), None, "extractive")
    };
    // Extractive fallback never replaces an LLM analysis.
    if method == "extractive"
        && case.analysis.as_ref().is_some_and(|a| a.method == "llm")
    {
        if let Some(cached) = whole_analysis_of_for(&case, true, private) {
            return Ok(Json(cached));
        }
    }
    let analysis = crate::court_cases::WholeCaseAnalysis {
        procedural_history: sections.procedural_history,
        issues: sections.issues,
        arguments: sections.arguments,
        orders: sections.orders,
        status: if sections.status.is_empty() {
            format!("Status on record: {}.",
                case.status.as_deref().unwrap_or("not on record"))
        } else {
            sections.status
        },
        next_steps: sections.next_steps,
        citations,
        documents_included: included,
        documents_unavailable: unavailable,
        generated_at: Some(chrono::Utc::now().to_rfc3339()),
        model,
        method: method.to_string(),
        hash: cache_key,
        order_count: crate::court_cases::visible_documents(&case, private).len(),
        incremental: incremental && method == "llm",
        new_orders,
    };
    let updated = state
        .court_cases
        .set_analysis(&canonical_key, analysis)
        .ok_or_else(|| not_found("court case not found"))?;
    let final_texts: Vec<String> = texts.iter()
        .filter(|(c, _)| case.documents.iter().any(|d| {
            is_final_order(d) && d.doc_id == c.doc_id
        }))
        .map(|(_, t)| t.clone()).collect();
    let (area, precedent) = crate::court_summary::classify_case_facets(&case, &final_texts);
    state.court_cases.set_facets(&canonical_key, area, precedent);
    if force {
        state.court_cases.note_provenance(&canonical_key, "analysis_by", &user.id);
        audit_shared(&state, &user, "Court case analysis regenerated", &canonical_key);
    }
    Ok(Json(whole_analysis_of_for(&updated, false, private).unwrap()))
}

/// GET /court-cases/coverage — G5 coverage dashboard counts over
/// our records only: cases/orders/documents by family/court/
/// bench, last updated, summary/analysis available,
/// needs-manual/stale, open-data/cause-list sourced. Counts
/// only, no case data; honest scope notes ride along.
pub async fn coverage(
    AuthUser(_user): AuthUser,
    State(state): State<AppState>,
) -> Json<crate::court_cases::Coverage> {
    ensure_grouped(&state);
    let reg = crate::court_registry::registry();
    let mut cov = state.court_cases.coverage(
        &|code| reg.court(code).map(|c| c.family.clone()),
        // Stale = synced before but past cadence; never-synced is
        // its own count, not double-counted as stale.
        &|c| c.last_synced_at.is_some() && sync_state_of(c) == "stale",
    );
    for b in cov.by_family.iter_mut() {
        if let Some(f) = reg.families().into_iter().find(|f| f.code == b.key) {
            b.label = f.name.clone();
        }
    }
    for b in cov.by_court.iter_mut() {
        if let Some(c) = reg.court(&b.key) {
            b.label = c.name.clone();
        }
    }
    for b in cov.by_bench.iter_mut() {
        if let Some(bench) = reg.benches.iter().find(|x| x.code == b.key) {
            b.label = bench.name.clone();
        }
    }
    Json(cov)
}

// --------------------------------------------------------- Phase D sync ---

/// Manual refresh: public-delta attempt, rate-limited per
/// user+case (1/min). Linked case: editor of every linked Space.
pub async fn refresh(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(canonical_key): Path<String>,
) -> Result<Json<CaseDetail>, ApiError> {
    ensure_grouped(&state);
    let case = state
        .court_cases
        .get(&canonical_key)
        .ok_or_else(|| not_found("court case not found"))?;
    require_shared_write(&state, &user, &canonical_key)?;
    if !crate::court_sync::refresh_limiter().allow(&format!("{}:{canonical_key}", user.id)) {
        return Err(legal_rag_common::Error::TooManyRequests(
            "refresh rate limit: one refresh per minute per case".into(),
        )
        .into());
    }
    audit_shared(&state, &user, "Court case refresh", &canonical_key);
    let (case, sync_state, reason) =
        attempt_public_delta(&state, case, Some(&user.id), true).await;
    Ok(Json(build_detail(&state, &user, case, Some(sync_state), reason)))
}

/// Daily sync core: due linked cases (adaptive cadence, disposed
/// stop) get a public-delta attempt. Corpus facts only — no case
/// data is read or written, so no Space gate applies. Called by
/// the in-app interval hook (main.rs) and the admin endpoint.
/// Sync batch cap per run (the 6h tick drains the rest).
const SYNC_BATCH_CAP: usize = 50;

/// Order due cases round-robin by court so one court's backlog
/// cannot starve others, capped at the batch size.
fn sync_batch(due: Vec<CourtCase>, cap: usize) -> Vec<CourtCase> {
    let mut by_court: std::collections::BTreeMap<String, std::collections::VecDeque<CourtCase>> =
        std::collections::BTreeMap::new();
    for case in due {
        by_court.entry(case.court_code.clone()).or_default().push_back(case);
    }
    let mut out = Vec::new();
    while out.len() < cap {
        let mut progressed = false;
        for queue in by_court.values_mut() {
            if out.len() >= cap {
                break;
            }
            if let Some(case) = queue.pop_front() {
                out.push(case);
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    out
}

pub async fn run_sync_due(state: &AppState) -> serde_json::Value {
    // Single-flight: overlapping ticks/admin runs must not
    // double-fetch the same portals.
    static SYNC_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
        std::sync::OnceLock::new();
    let Ok(_guard) = SYNC_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .try_lock()
    else {
        return serde_json::json!({
            "due": 0, "fresh": 0, "needs_manual": 0, "stale": 0,
            "skipped": "sync already running",
        });
    };
    ensure_grouped(state);
    let now = chrono::Utc::now();
    let today = crate::cases::ist_date(now);
    let linked: std::collections::HashSet<String> = state
        .court_cases
        .all_links()
        .into_iter()
        .map(|l| l.case_key)
        .collect();
    // Filter before clone (linked_cases), due-filter, then
    // round-robin + cap.
    let due: Vec<CourtCase> = state
        .court_cases
        .linked_cases(&linked)
        .into_iter()
        .filter(|c| crate::court_sync::sync_due(c, now, today))
        .collect();
    let due_total = due.len();
    let batch = sync_batch(due, SYNC_BATCH_CAP);
    let (mut fresh, mut needs_manual, mut stale) = (0usize, 0usize, 0usize);
    // Pace per court: the public-fetch limiter allows 1 request
    // / 2s / court; sleep out the interval instead of burning
    // the attempt on a RateLimited outcome.
    let mut last_fetch: std::collections::HashMap<String, std::time::Instant> =
        std::collections::HashMap::new();
    for case in &batch {
        if let Some(t) = last_fetch.get(&case.court_code) {
            let wait = std::time::Duration::from_secs(2).saturating_sub(t.elapsed());
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
        last_fetch.insert(case.court_code.clone(), std::time::Instant::now());
        let (_, sync_state, _) = attempt_public_delta(state, case.clone(), None, false).await;
        match sync_state {
            "fresh" => fresh += 1,
            "needs_manual" => needs_manual += 1,
            _ => stale += 1,
        }
    }
    serde_json::json!({
        "due": due_total, "attempted": batch.len(), "fresh": fresh,
        "needs_manual": needs_manual, "stale": stale,
    })
}

/// POST /court-cases/sync/run — admin only (existing AdminUser
/// pattern; sync touches corpus facts, never Space case data).
pub async fn sync_run(
    legal_rag_auth::AdminUser(_admin): legal_rag_auth::AdminUser,
    State(state): State<AppState>,
) -> Json<serde_json::Value> {
    Json(run_sync_due(&state).await)
}

/// GET /court-cases/alerts — change events on cases linked to
/// matters in Spaces the caller belongs to (derived on read like
/// reminders; count for the dashboard widget). No admin bypass:
/// an admin outside the Space sees nothing.
pub async fn alerts(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
) -> Json<serde_json::Value> {
    ensure_grouped(&state);
    let roles = state.spaces.roles_for(&user.id);
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for link in state.court_cases.all_links() {
        let Some(matter) = state.matters.get(&link.matter_id) else { continue };
        let Some(space_id) = &matter.space_id else { continue };
        if !roles.contains_key(space_id) {
            continue;
        }
        for event in state.court_cases.change_events(Some(&link.case_key)) {
            if !seen.insert((event.id.clone(), matter.id.clone())) {
                continue;
            }
            out.push(serde_json::json!({
                "id": event.id, "case_key": event.case_key,
                "matter_id": matter.id, "matter_title": matter.title,
                "field": event.field, "old_value": event.old_value,
                "new_value": event.new_value, "source": event.source,
                "detected_at": event.detected_at,
            }));
        }
    }
    out.sort_by(|a, b| b["detected_at"].as_str().cmp(&a["detected_at"].as_str()));
    let count = out.len();
    out.truncate(100);
    Json(serde_json::json!({ "count": count, "alerts": out }))
}

/// GET /court-cases/{key}/proposals — pending/decided hearing
/// proposals for matters the caller is a Space member of.
pub async fn proposals(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(canonical_key): Path<String>,
) -> Json<Vec<crate::court_cases::HearingProposalRecord>> {
    let roles = state.spaces.roles_for(&user.id);
    let out = state
        .court_cases
        .proposals_for_case(&canonical_key)
        .into_iter()
        .filter(|p| {
            state.matters.get(&p.matter_id).is_some_and(|m| {
                m.space_id.as_ref().is_some_and(|sid| roles.contains_key(sid))
            })
        })
        .collect();
    Json(out)
}

/// Confirm a proposal: creates the hearing (10:30 IST, the usual
/// court start — human edits after). Space editor/owner only.
/// Claim-first + idempotent: the proposal is atomically claimed
/// (pending -> confirmed) before any hearing write, a repeat
/// confirm returns the same hearing, and an existing
/// court-sync hearing for (matter, date) is reused, never
/// duplicated. Confirms are serialised so the dedupe check and
/// hearing creation cannot race.
pub async fn confirm_proposal(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    static CONFIRM_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
        std::sync::OnceLock::new();
    let _guard = CONFIRM_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let proposal = state
        .court_cases
        .proposal(&id)
        .ok_or_else(|| not_found("proposal not found"))?;
    let matter = state
        .matters
        .get(&proposal.matter_id)
        .ok_or_else(|| not_found("brief not found"))?;
    crate::routes::matters::require_case_write(&state, &user, &matter)?;
    if proposal.status == "confirmed" {
        // Idempotent re-confirm: same hearing, no duplicate.
        return Ok(Json(serde_json::json!({
            "proposal": proposal, "hearing_id": proposal.hearing_id,
        })));
    }
    if proposal.status != "pending" {
        return Err(bad_request("proposal already decided".into()));
    }
    let date = chrono::NaiveDate::parse_from_str(&proposal.proposed_date, "%Y-%m-%d")
        .map_err(|_| bad_request("proposal date invalid".into()))?;
    let hearing_at = date.and_hms_opt(5, 0, 0).unwrap().and_utc(); // 10:30 IST
    // Claim first (atomic under the store lock).
    let claimed = state
        .court_cases
        .decide_proposal(&id, "confirmed", None)
        .ok_or_else(|| bad_request("proposal already decided".into()))?;
    // Dedupe (matter, date, source=court-sync).
    let existing = state
        .cases
        .list_hearings(&matter.id)
        .into_iter()
        .find(|h| h.hearing_at == hearing_at && h.source.as_deref() == Some("court-sync"));
    let hearing_id = match existing {
        Some(h) => h.id,
        None => {
            let now = chrono::Utc::now();
            match state.cases.upsert_hearing(crate::cases::Hearing {
                id: String::new(),
                matter_id: matter.id.clone(),
                space_id: matter.space_id.clone().unwrap_or_default(),
                hearing_at,
                court: None,
                bench: None,
                purpose: "Court hearing (synced next date)".to_string(),
                outcome: None,
                next_date: None,
                next_hearing_id: None,
                order_document_id: None,
                source: Some("court-sync".to_string()),
                created_by: user.id.clone(),
                created_at: now,
                updated_at: now,
            }) {
                Ok(h) => h.id,
                Err(e) => {
                    state.court_cases.reopen_proposal(&id);
                    return Err(bad_request(e));
                }
            }
        }
    };
    state.court_cases.set_proposal_hearing(&id, &hearing_id);
    let decided = state.court_cases.proposal(&id).unwrap_or(claimed);
    audit_link(&state, &user, &matter, "Synced hearing confirmed", &proposal.case_key);
    Ok(Json(serde_json::json!({
        "proposal": decided, "hearing_id": hearing_id,
    })))
}

/// Discard a proposal: writes nothing to the matter.
pub async fn discard_proposal(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let proposal = state
        .court_cases
        .proposal(&id)
        .ok_or_else(|| not_found("proposal not found"))?;
    let matter = state
        .matters
        .get(&proposal.matter_id)
        .ok_or_else(|| not_found("brief not found"))?;
    crate::routes::matters::require_case_write(&state, &user, &matter)?;
    let decided = state
        .court_cases
        .decide_proposal(&id, "discarded", None)
        .ok_or_else(|| bad_request("proposal already decided".into()))?;
    Ok(Json(serde_json::json!({ "proposal": decided })))
}

/// Grouping dry-run counts over current corpus documents.
/// Admin only; mutates nothing. (PG tables are reserved schema;
/// there is no PG backfill to pre-flight.)
pub async fn backfill_dry_run(
    legal_rag_auth::AdminUser(_admin): legal_rag_auth::AdminUser,
    State(state): State<AppState>,
) -> Json<GroupingCounts> {
    let mut docs = corpus_docs(&state);
    // Bounded header scan for INSC-only/skipped candidates so
    // counts show extraction yield; mutates nothing.
    let mut scanned = 0;
    for d in docs.iter_mut() {
        if scanned >= 500 { break; }
        let needs = crate::court_cases::parse_document(d)
            .is_none_or(|p| p.case_type.as_deref() == Some("INSC"));
        if needs && d.source_uri.starts_with("s3://") {
            scanned += 1;
            d.header_text = state.rag.document_text(&d.id, 4000).await.ok()
                .filter(|t| !t.trim().is_empty());
        }
    }
    Json(crate::court_cases::CourtCaseStore::dry_run(&docs))
}

#[derive(Deserialize)]
pub struct OpenDataIngestRequest {
    /// Default true: counts only, store untouched. Operator sets
    /// false explicitly to merge.
    #[serde(default = "default_true")]
    pub dry_run: bool,
    #[serde(default)]
    pub records: Vec<crate::open_data::OpenDataRecord>,
    /// JSON array / {"records":[...]} / JSONL text (parquet
    /// shards converted by the operator; see open_data.rs).
    #[serde(default)]
    pub records_text: Option<String>,
    /// Withheld-order identifiers (CNR / pdf url / key / basename):
    /// blocked on ingest and removed if already stored.
    #[serde(default)]
    pub withheld: Vec<String>,
    /// Fetch records from this HTTPS JSON/JSONL index (or
    /// LEGAL_RAG_OPEN_DATA_INDEX_URL) instead of the body.
    #[serde(default)]
    pub fetch: bool,
    #[serde(default)]
    pub index_url: Option<String>,
}

fn default_true() -> bool {
    true
}

/// POST /court-cases/open-data/ingest — G1 operator ingest,
/// admin only (same gate as backfill dry-run / sync run; shared
/// corpus facts, no Space data, no admin bypass into matters).
pub async fn open_data_ingest(
    legal_rag_auth::AdminUser(_admin): legal_rag_auth::AdminUser,
    State(state): State<AppState>,
    Json(req): Json<OpenDataIngestRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let mut records = req.records;
    if let Some(text) = &req.records_text {
        records.extend(crate::open_data::parse_records(text).map_err(bad_request)?);
    }
    if req.fetch {
        let url = req
            .index_url
            .clone()
            .or_else(crate::open_data::configured_index_url)
            .ok_or_else(|| {
                bad_request("fetch=true needs index_url or LEGAL_RAG_OPEN_DATA_INDEX_URL".into())
            })?;
        records.extend(crate::open_data::fetch_index(&url).await.map_err(bad_request)?);
    }
    if records.is_empty() && req.withheld.is_empty() {
        return Err(bad_request("no records and no withheld list".into()));
    }
    let now = chrono::Utc::now().to_rfc3339();
    let counts = state
        .court_cases
        .apply_open_data(&records, &req.withheld, req.dry_run, &now);
    Ok(Json(serde_json::json!({
        "dry_run": req.dry_run,
        "counts": counts,
        "source": crate::open_data::SOURCE,
        "attribution": crate::open_data::ATTRIBUTION,
        "license": crate::open_data::LICENSE,
    })))
}


/// GET /court-cases/cause-list/adapters — G2 P1 adapter registry
/// (forum/bench/URL template/terms/rate limit; URL templates are
/// labelled url_verified=false until confirmed live). Admin only.
pub async fn cause_list_adapters(
    legal_rag_auth::AdminUser(_admin): legal_rag_auth::AdminUser,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "adapters": crate::cause_list::ADAPTERS }))
}

#[derive(Deserialize)]
pub struct CauseListIngestRequest {
    pub adapter_id: String,
    /// Default true: match counts only, store untouched.
    #[serde(default = "default_true")]
    pub dry_run: bool,
    /// YYYY-MM-DD the list is for (wins over a header date;
    /// required for fetch template substitution).
    #[serde(default)]
    pub date: Option<String>,
    /// Extracted cause-list text (operator took it from the
    /// public PDF). Preferred path; no fetch needed.
    #[serde(default)]
    pub text: Option<String>,
    /// Fetch the adapter URL template (host-pinned, rate-limited,
    /// size-capped) instead of posting text.
    #[serde(default)]
    pub fetch: bool,
    /// Operator-confirmed URL override; host must still be the
    /// adapter's official host.
    #[serde(default)]
    pub url: Option<String>,
}

/// POST /court-cases/cause-list/ingest — G2 operator ingest,
/// admin only. Matched entries record a hearing with cause-list
/// provenance; a next-date change alerts + proposes (pending),
/// never writes a calendar hearing silently.
pub async fn cause_list_ingest(
    legal_rag_auth::AdminUser(_admin): legal_rag_auth::AdminUser,
    State(state): State<AppState>,
    Json(req): Json<CauseListIngestRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let adapter = crate::cause_list::adapter(&req.adapter_id).ok_or_else(|| {
        bad_request(format!("unknown cause-list adapter: {}", req.adapter_id))
    })?;
    if let Some(date) = &req.date {
        chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
            .map_err(|_| bad_request("date must be YYYY-MM-DD".into()))?;
    }
    if let Some(url) = &req.url {
        if !crate::cause_list::url_ok(adapter, url) {
            return Err(bad_request(
                "url must be public https on the adapter's official host".into()));
        }
    }
    let mut source_url = req.url.clone();
    let text = match (&req.text, req.fetch) {
        (Some(text), _) if !text.trim().is_empty() => text.clone(),
        (_, true) => {
            let url = match &req.url {
                Some(url) => url.clone(),
                None => {
                    let date = req.date.as_deref().ok_or_else(|| {
                        bad_request("fetch=true needs date (template) or url".into())
                    })?;
                    adapter.url_template.replace("{date}", date)
                }
            };
            source_url = Some(url.clone());
            crate::cause_list::fetch_cause_list_text(adapter, &url)
                .await
                .map_err(bad_request)?
        }
        _ => return Err(bad_request("post extracted `text` or set fetch=true".into())),
    };
    ensure_grouped(&state);
    let entries = crate::cause_list::parse_cause_list(&text, req.date.as_deref());
    if entries.is_empty() {
        return Err(bad_request("no cause-list entries parsed from text".into()));
    }
    let now = chrono::Utc::now();
    let report = crate::cause_list::ingest(
        &state.court_cases,
        adapter,
        &entries,
        source_url.as_deref(),
        req.dry_run,
        &now.to_rfc3339(),
        &now.format("%Y-%m-%d").to_string(),
    );
    Ok(Json(serde_json::json!({
        "report": report,
        "adapter_url_verified": adapter.url_verified,
        "terms_note": adapter.terms_note,
    })))
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn search_detail_dry_run_over_grouped_corpus() {
        let (state, token) = crate::state::test_support::test_state(false);
        let mut docs = std::collections::HashMap::new();
        for (id, uri, title) in [
            ("d1", "s3://b/NCLT/Delhi/2024/CP-123-2024__ABC_vs_XYZ__2024-05-01__a.pdf", "Final order 1"),
            ("d2", "s3://b/NCLT/Delhi/2024/CP-123-2024__ABC_vs_XYZ__2024-06-01__b.pdf", "Final order 2"),
        ] {
            docs.insert(id.to_string(), legal_rag_rag::DocumentInfo {
                id: id.to_string(),
                title: title.to_string(),
                source_uri: uri.to_string(),
                chars: 10,
                chunks: 1,
                chunk_ids: vec!["c1".to_string()],
                ingested_at: chrono::Utc::now(),
                meta: Default::default(),
                uploaded_by: None,
            });
        }
        state.rag.restore_documents(docs, std::collections::HashMap::new());
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let get = |path: String| {
            let (client, token) = (client.clone(), token.clone());
            async move {
                client.get(path).bearer_auth(token).send().await.unwrap()
            }
        };

        // Standby: ensure_grouped is a no-op (no grouping, no save).
        state.set_standby(true);
        let resp = get(format!("{base}/api/v1/court-cases/search?court=NCLT")).await;
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["results"].as_array().unwrap().len(), 0, "standby must not group");
        assert_eq!(body["total"], 0);
        state.set_standby(false);

        // Unauthenticated: 401.
        let resp = client.get(format!("{base}/api/v1/court-cases/search")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

        let resp = get(format!(
            "{base}/api/v1/court-cases/search?court=NCLT&case_type=CP&number=123&year=2024"
        )).await;
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["total"], 1);
        assert_eq!(body["results"].as_array().unwrap().len(), 1);
        assert_eq!(body["results"][0]["orders_count"], 2);
        // G3: exact identifier first, facets + provenance/freshness.
        assert_eq!(body["results"][0]["exact"], true);
        assert_eq!(body["results"][0]["match_reason"], "exact_case_number");
        assert_eq!(body["results"][0]["provenance_label"], "Corpus records");
        assert_eq!(body["results"][0]["freshness"], "not_synced");
        assert_eq!(body["results"][0]["document_types"], serde_json::json!(["pdf"]));
        assert_eq!(body["results"][0]["latest_order"]["order_date"], "2024-06-01");
        assert!(body["facets"]["court"].as_array().unwrap().iter()
            .any(|f| f["value"] == "NCLT" && f["count"] == 1));
        assert_eq!(body["unavailable_facets"],
            serde_json::json!(["practice_area", "precedent"]));
        // Search strips aliases/provenance/S3 URIs.
        assert_eq!(body["results"][0]["aliases"], serde_json::json!({}));
        assert_eq!(body["results"][0]["provenance"], serde_json::json!({}));
        assert!(!body.to_string().contains("s3://"), "no s3 uri in search: {body}");
        let key = body["results"][0]["canonical_key"].as_str().unwrap().to_string();

        let resp = get(format!(
            "{base}/api/v1/court-cases/{}",
            key.replace(':', "%3A")
        )).await;
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["case"]["canonical_key"], key);
        assert_eq!(body["orders"].as_array().unwrap().len(), 2);
        assert_eq!(body["orders"][0]["order_date"], "2024-05-01");
        assert!(body["orders"][0].get("source_uri").is_none(), "detail orders: no raw s3 key");
        assert!(body["orders"][0]["content_hash"].is_string());
        assert_eq!(body["orders"][0]["doc_id"], "d1");
        assert_eq!(body["orders"][0]["document_type"], "pdf");
        assert!(body["orders"][0]["source_url"].is_null(), "no s3 link: {body}");
        assert!(body["hearingHistory"].as_array().unwrap().is_empty());
        assert!(body["linked_matters"].as_array().unwrap().is_empty());

        let resp = get(format!("{base}/api/v1/court-cases/backfill/dry-run")).await;
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["cases"], 1);
        assert_eq!(body["case_documents"], 2);

        let resp = get(format!("{base}/api/v1/court-cases/NOPE")).await;
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn lookup_import_link_permissions() {
        // GSTAT has no registry portal URL: lookup creates a shell
        // and returns needs_manual with no network call.
        let (state, admin_token) = crate::state::test_support::test_state(false);
        let (owner, owner_tokens) = state.auth.register("owner@court.test", "court-test-password").unwrap();
        let (viewer, viewer_tokens) = state.auth.register("viewer@court.test", "court-test-password").unwrap();
        let space = state.spaces.create("Chamber", &owner.id, "owner@court.test").unwrap();
        state.spaces.upsert_member(&space.id, &viewer.id, "viewer@court.test", "viewer").unwrap();
        let matter = state.matters.create("Rao v State", "", "General", "", "owner@court.test", Some(space.id.clone())).unwrap();
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let call = |method: &str, path: String, token: String, body: Option<serde_json::Value>| {
            let client = client.clone();
            let method = method.to_string();
            async move {
                let mut req = match method.as_str() {
                    "POST" => client.post(path),
                    "DELETE" => client.delete(path),
                    _ => client.get(path),
                }
                .bearer_auth(token);
                if let Some(b) = body {
                    req = req.json(&b);
                }
                let resp = req.send().await.unwrap();
                let status = resp.status().as_u16();
                (status, resp.json::<serde_json::Value>().await.unwrap_or_default())
            }
        };
        let owner_t = owner_tokens.access_token;
        let viewer_t = viewer_tokens.access_token;

        // Lookup miss -> shell + needs_manual; bad selection -> 400.
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/lookup"), owner_t.clone(),
            Some(serde_json::json!({"court": "GSTAT", "bench": "GSTAT:DELHI", "case_type": "Appeal", "number": "7", "year": 2026}))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["sync_state"], "needs_manual");
        assert_eq!(body["case"]["source"], "user-lookup");
        let key = body["case"]["canonical_key"].as_str().unwrap().to_string();
        let (status, _) = call("POST", format!("{base}/api/v1/court-cases/lookup"), owner_t.clone(),
            Some(serde_json::json!({"court": "NOPE", "case_type": "X", "number": "1", "year": 2026}))).await;
        assert_eq!(status, 400);
        let (status, _) = call("POST", format!("{base}/api/v1/court-cases/lookup"), owner_t.clone(),
            Some(serde_json::json!({"court": "GSTAT"}))).await;
        assert_eq!(status, 400);

        // User-reported SC format: messy citation in the number
        // field resolves to Civil Appeal 1926/2010 canonical key,
        // SCI fallback links present, no fabricated CNR/diary.
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/lookup"), owner_t.clone(),
            Some(serde_json::json!({"court": "SC", "bench": "SC:PB",
                "number": "C.A. No.-001926-001926 - 2010"}))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["case"]["canonical_key"], "SC:SC:PB:CA:1926:2010", "{body}");
        assert_eq!(body["case"]["case_number"], "1926");
        assert_eq!(body["case"]["case_year"], 2010);
        assert!(body["case"]["cnr"].is_null(), "CNR needs diary no.: {body}");
        let links = body["fallback"][3]["links"].as_array().unwrap();
        assert!(links.iter().any(|l| l["url"].as_str().unwrap()
            .contains("sci.gov.in")), "{links:?}");
        assert!(links.iter().any(|l| l["url"].as_str().unwrap()
            .contains("scr.sci.gov.in")), "{links:?}");

        // Manual import validation: non-official source refused.
        let import_path = format!("{base}/api/v1/court-cases/{}/import", key.replace(':', "%3A"));
        let (status, _) = call("POST", import_path.clone(), owner_t.clone(),
            Some(serde_json::json!({"source_url": "https://evil.example.com/x", "status": "Pending"}))).await;
        assert_eq!(status, 400);
        let (status, _) = call("POST", import_path.clone(), owner_t.clone(),
            Some(serde_json::json!({"source_url": "https://gst.gov.in/x", "next_hearing_date": "15-02-2027"}))).await;
        assert_eq!(status, 400, "date must be YYYY-MM-DD");
        let (status, body) = call("POST", import_path.clone(), owner_t.clone(),
            Some(serde_json::json!({
                "source_url": "https://gst.gov.in/case/7", "status": "Pending",
                "next_hearing_date": "2027-02-15",
                "hearings": [{"hearing_date": "2027-02-15", "purpose": "Arguments"}],
            }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["sync_state"], "fresh");
        assert_eq!(body["case"]["status"], "Pending");
        assert_eq!(body["case"]["source"], "official-manual");
        assert_eq!(body["hearingHistory"].as_array().unwrap().len(), 1);

        // Link: viewer denied 403, admin non-member denied 404,
        // owner links; linked import then requires Space editor.
        let link_path = format!("{base}/api/v1/matters/{}/court-case-link", matter.id);
        let (status, _) = call("POST", link_path.clone(), viewer_t.clone(),
            Some(serde_json::json!({"canonical_key": key}))).await;
        assert_eq!(status, 403, "viewer cannot link");
        let (status, _) = call("POST", link_path.clone(), admin_token.clone(),
            Some(serde_json::json!({"canonical_key": key}))).await;
        assert_eq!(status, 404, "admin non-member: no bypass");
        let (status, body) = call("POST", link_path.clone(), owner_t.clone(),
            Some(serde_json::json!({"canonical_key": key}))).await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = call("GET", link_path.clone(), viewer_t.clone(), None).await;
        assert_eq!(status, 200);
        assert_eq!(body.as_array().unwrap().len(), 1);
        let (status, _) = call("GET", link_path.clone(), admin_token.clone(), None).await;
        assert_eq!(status, 404);
        // Now linked: viewer + admin cannot import, owner can.
        for token in [viewer_t.clone(), admin_token.clone()] {
            let (status, _) = call("POST", import_path.clone(), token,
                Some(serde_json::json!({"source_url": "https://gst.gov.in/case/7", "status": "Disposed"}))).await;
            assert_eq!(status, 403);
        }
        // Unlink by owner; audit recorded.
        let (status, body) = call("DELETE", link_path.clone(), owner_t.clone(),
            Some(serde_json::json!({"canonical_key": key}))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["removed"], true);
        assert!(state.activity.for_matter(&matter.id, 10).iter()
            .any(|e| e.title == "Court case linked"));
        // Dry-run is admin-only; parties are capped.
        let (status, _) = call("GET", format!("{base}/api/v1/court-cases/backfill/dry-run"),
            owner_t.clone(), None).await;
        assert_eq!(status, 403, "dry-run admin only");
        let (status, _) = call("POST", import_path.clone(), owner_t.clone(),
            Some(serde_json::json!({
                "source_url": "https://gst.gov.in/case/7",
                "petitioners": (0..51).map(|i| format!("P{i}")).collect::<Vec<_>>(),
            }))).await;
        assert_eq!(status, 400, "parties capped");
    }

    /// Phase E: extractive fallback labelled, cache hit, hash-change
    /// regen, force regen; LLM path metered + quota refusal.
    #[tokio::test]
    async fn summary_cache_fallback_and_llm_quota() {
        let (mut state, token) = crate::state::test_support::test_state(false);
        let report = state
            .rag
            .process_document_complete_with_password(
                "final-order.txt",
                b"IN THE NATIONAL COMPANY LAW TRIBUNAL\nABC Pvt Ltd vs XYZ Ltd\nArguments heard in part. List on 15.02.2027.",
                None,
                None,
                None,
                Some("s3://b/NCLT/Delhi/2024/CP-123-2024__ABC_vs_XYZ__2024-05-01__a.pdf".into()),
            )
            .await
            .unwrap();
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let call = |method: &str, path: String, token: String, body: Option<serde_json::Value>| {
            let client = client.clone();
            let method = method.to_string();
            async move {
                let mut req = match method.as_str() {
                    "POST" => client.post(path),
                    _ => client.get(path),
                }
                .bearer_auth(token);
                if let Some(b) = body {
                    req = req.json(&b);
                }
                let resp = req.send().await.unwrap();
                let status = resp.status().as_u16();
                (status, resp.json::<serde_json::Value>().await.unwrap_or_default())
            }
        };
        // Group + find key.
        let (status, body) = call("GET", format!("{base}/api/v1/court-cases/search?court=NCLT"),
            token.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        let key = body["results"][0]["canonical_key"].as_str().unwrap().to_string();
        let enc = key.replace(':', "%3A");
        let summary_path = format!("{base}/api/v1/court-cases/{enc}/summary");

        // No summary yet: GET 200 insufficient_data (never 404 for
        // an existing case). POST with no LLM configured: labelled
        // extractive, citations carry doc + chunk ids.
        let (status, body) = call("GET", summary_path.clone(), token.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "insufficient_data", "{body}");
        assert!(!body["fallback"].as_array().unwrap().is_empty(), "{body}");
        let (status, body) = call("POST", summary_path.clone(), token.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["method"], "extractive");
        assert!(body["model"].is_null());
        assert_eq!(body["cached"], false);
        assert!(body["summary"].as_str().unwrap().starts_with("Extractive summary (no AI model)"));
        assert_eq!(body["citations"][0]["doc_id"], report.doc_id);
        assert!(!body["citations"][0]["chunk_ids"].as_array().unwrap().is_empty());
        let generated_at = body["generated_at"].as_str().unwrap().to_string();

        // Cache hit: same generated_at, cached=true. GET serves it.
        let (status, body) = call("POST", summary_path.clone(), token.clone(),
            Some(serde_json::json!({}))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["cached"], true);
        assert_eq!(body["generated_at"], generated_at);
        let (status, body) = call("GET", summary_path.clone(), token.clone(), None).await;
        assert_eq!(status, 200);
        assert_eq!(body["cached"], true);

        // Newer order (manual import) changes the latest-order hash:
        // next POST regenerates instead of serving cache.
        let (status, _) = call("POST", format!("{base}/api/v1/court-cases/{enc}/import"),
            token.clone(), Some(serde_json::json!({
                "source_url": "https://nclt.gov.in/case/123", "status": "Pending",
                "next_hearing_date": "2027-02-15",
                "orders": [{"order_date": "2024-06-01", "title": "Final order 2", "order_type": "final"}],
            }))).await;
        assert_eq!(status, 200);
        let (status, body) = call("POST", summary_path.clone(), token.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["cached"], false, "hash change must regenerate");
        assert!(body["summary"].as_str().unwrap().contains("2027-02-15"));
        // Force regenerates even with an unchanged hash.
        let (status, body) = call("POST", summary_path.clone(), token.clone(),
            Some(serde_json::json!({"force": true}))).await;
        assert_eq!(status, 200);
        assert_eq!(body["cached"], false);

        // LLM configured (mock): method=llm, model label, usage charged.
        let (llm_user, llm_tokens) = state.auth.register("llm@court.test", "court-test-password").unwrap();
        let mock: std::sync::Arc<dyn legal_rag_rag::LlmClient> = std::sync::Arc::new(
            legal_rag_rag::MockLlm::new(
                "{\"summary\": \"Part-heard; listed 15 Feb 2027.\", \
                 \"headnote\": \"Part-heard.\", \"key_facts\": [\"Next: 2027-02-15\"]}",
            ),
        );
        state.llm_uncached = mock.clone();
        state.dyn_llm = Some(std::sync::Arc::new(legal_rag_rag::DynamicLlm::new(
            mock, None, None, "mock-model-1",
        )));
        let base2 = crate::routes::spawn_test_server(state.clone()).await;
        let path2 = format!("{base2}/api/v1/court-cases/{enc}/summary");
        let before = state.billing.usage_of(&llm_user.id).total();
        let (status, body) = call("POST", path2.clone(), llm_tokens.access_token.clone(),
            Some(serde_json::json!({"force": true}))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["method"], "llm");
        assert_eq!(body["model"], "mock-model-1");
        assert_eq!(body["summary"], "Part-heard; listed 15 Feb 2027.");
        assert!(state.billing.usage_of(&llm_user.id).total() > before, "usage charged");

        // Quota exhausted: 402, no generation.
        state.billing.add_usage(&llm_user.id, &legal_rag_rag::usage::UsageTotals {
            llm_prompt_tokens: 60_000, ..Default::default()
        }).unwrap();
        let (status, _) = call("POST", path2.clone(), llm_tokens.access_token,
            Some(serde_json::json!({"force": true}))).await;
        assert_eq!(status, 402, "quota refusal");
        // Force rate limit per user+case: second force in a minute 429.
        let (_fu, force_tokens) = state.auth.register("force@court.test", "court-test-password").unwrap();
        let (status, _) = call("POST", path2.clone(), force_tokens.access_token.clone(),
            Some(serde_json::json!({"force": true}))).await;
        assert_eq!(status, 200);
        let (status, _) = call("POST", path2, force_tokens.access_token,
            Some(serde_json::json!({"force": true}))).await;
        assert_eq!(status, 429, "summary force rate limit");
    }


    /// G5: whole-case analysis (extractive cache/citations/
    /// unavailable, LLM quota + incremental), inferred facets in
    /// search, coverage dashboard counts.
    #[tokio::test]
    async fn g5_analysis_facets_coverage() {
        let (mut state, token) = crate::state::test_support::test_state(false);
        let report = state.rag.process_document_complete_with_password(
            "final-order.txt",
            b"INCOME TAX APPEAL\nAlpha vs Commissioner of Income Tax\n              The issue is whether the addition under the Income Tax Act can stand.\n              Learned counsel submitted that it cannot. Question of law framed.",
            None, None, None,
            Some("s3://b/NCLT/Delhi/2024/CP-123-2024__ABC_vs_XYZ__2024-05-01__a.pdf".into()),
        ).await.unwrap();
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let call = |method: &str, path: String, token: String, body: Option<serde_json::Value>| {
            let client = client.clone();
            let method = method.to_string();
            async move {
                let mut req = match method.as_str() {
                    "POST" => client.post(path),
                    _ => client.get(path),
                }.bearer_auth(token);
                if let Some(b) = body { req = req.json(&b); }
                let resp = req.send().await.unwrap();
                let status = resp.status().as_u16();
                (status, resp.json::<serde_json::Value>().await.unwrap_or_default())
            }
        };
        let (status, body) = call("GET",
            format!("{base}/api/v1/court-cases/search?court=NCLT"), token.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        let key = body["results"][0]["canonical_key"].as_str().unwrap().to_string();
        let enc = key.replace(':', "%3A");
        let analysis_path = format!("{base}/api/v1/court-cases/{enc}/analysis");

        // No analysis yet 404; POST extractive with cited orders.
        let (status, _) = call("GET", analysis_path.clone(), token.clone(), None).await;
        assert_eq!(status, 404);
        let (status, body) = call("POST", analysis_path.clone(), token.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["method"], "extractive");
        assert_eq!(body["cached"], false);
        assert_eq!(body["order_count"], 1);
        assert!(body["hash"].as_str().unwrap().contains(":1:"), "{body}");
        assert!(body["procedural_history"].as_str().unwrap()
            .contains("Extractive analysis (no AI model)"), "{body}");
        assert!(body["issues"].to_string().contains("addition"), "{body}");
        assert!(body["arguments"].to_string().contains("submitted"), "{body}");
        assert!(body["orders"].to_string().contains("2024-05-01")
            && body["orders"].to_string().contains(&report.doc_id), "{body}");
        assert_eq!(body["citations"][0]["doc_id"], report.doc_id);
        assert_eq!(body["documents_included"].as_array().unwrap().len(), 1);
        assert_eq!(body["documents_unavailable"].as_array().unwrap().len(), 0);
        let generated_at = body["generated_at"].as_str().unwrap().to_string();

        // Cache hit (hash + order count unchanged), GET serves it.
        let (status, body) = call("POST", analysis_path.clone(), token.clone(),
            Some(serde_json::json!({}))).await;
        assert_eq!(status, 200);
        assert_eq!(body["cached"], true);
        assert_eq!(body["generated_at"], generated_at);

        // Inferred facet stored from order text, searchable, and
        // no longer named unavailable.
        let (status, body) = call("GET",
            format!("{base}/api/v1/court-cases/search?practice_area=tax"),
            token.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["total"], 1, "{body}");
        assert_eq!(body["results"][0]["practice_area"]["value"], "tax");
        assert!(body["results"][0]["practice_area"]["confidence"].as_f64().unwrap() > 0.5);
        assert!(body["results"][0]["practice_area"]["provenance"].as_str().unwrap()
            .contains("inferred"));
        assert!(body["facets"]["practice_area"].as_array().unwrap().iter()
            .any(|f| f["value"] == "tax" && f["count"] == 1), "{body}");
        assert!(!body["unavailable_facets"].as_array().unwrap().iter()
            .any(|f| f == "practice_area"), "{body}");
        assert!(body["results"][0]["analysis"].is_null(),
            "search strips analysis text: {body}");

        // Imported order without text: regenerates, listed
        // unavailable with reason, order count in cache key moves.
        let (status, _) = call("POST", format!("{base}/api/v1/court-cases/{enc}/import"),
            token.clone(), Some(serde_json::json!({
                "source_url": "https://nclt.gov.in/case/123", "status": "Pending",
                "next_hearing_date": "2027-02-15",
                "orders": [{"order_date": "2024-06-01", "title": "Final order 2", "order_type": "final"}],
            }))).await;
        assert_eq!(status, 200);
        let (status, body) = call("POST", analysis_path.clone(), token.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["cached"], false);
        assert_eq!(body["order_count"], 2);
        assert_eq!(body["documents_unavailable"].as_array().unwrap().len(), 1);
        assert!(body["documents_unavailable"][0]["reason"].as_str().unwrap()
            .contains("no document text"), "{body}");
        assert!(body["next_steps"].to_string().contains("2027-02-15"), "{body}");

        // Coverage dashboard: counts + honest notes + labels.
        let (status, body) = call("GET",
            format!("{base}/api/v1/court-cases/coverage"), token.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["cases"], 1);
        assert_eq!(body["orders"], 2);
        assert_eq!(body["documents"], 1);
        assert_eq!(body["documents_unavailable"], 1);
        assert_eq!(body["analysis_available"], 1);
        assert_eq!(body["practice_area_inferred"], 1);
        assert!(body["notes"].to_string().contains("our records only"), "{body}");
        assert!(body["by_court"].as_array().unwrap().iter()
            .any(|b| b["key"] == "NCLT" && b["label"] != "NCLT"), "{body}");
        assert!(body["by_family"].as_array().unwrap().iter()
            .any(|b| b["key"] == "tribunal" && b["cases"] == 1), "{body}");

        // LLM path: quota-counted; then a new corpus order makes
        // the next regeneration incremental.
        let (llm_user, llm_tokens) =
            state.auth.register("llm5@court.test", "court-test-password").unwrap();
        let mock: std::sync::Arc<dyn legal_rag_rag::LlmClient> = std::sync::Arc::new(
            legal_rag_rag::MockLlm::new(
                "{\"procedural_history\": \"Filed 2024, part-heard.\", \
                  \"issues\": [\"Whether addition stands\"], \
                  \"arguments\": [\"Petitioner: no\"], \
                  \"orders\": [\"2024-05-01 doc: issue framed\"], \
                  \"status\": \"Pending\", \"next_steps\": [\"List 2027-02-15\"]}",
            ),
        );
        state.llm_uncached = mock.clone();
        state.dyn_llm = Some(std::sync::Arc::new(legal_rag_rag::DynamicLlm::new(
            mock, None, None, "mock-model-1",
        )));
        let base2 = crate::routes::spawn_test_server(state.clone()).await;
        let path2 = format!("{base2}/api/v1/court-cases/{enc}/analysis");
        let before = state.billing.usage_of(&llm_user.id).total();
        let (status, body) = call("POST", path2.clone(), llm_tokens.access_token.clone(),
            Some(serde_json::json!({"force": true}))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["method"], "llm");
        assert_eq!(body["incremental"], false);
        assert!(state.billing.usage_of(&llm_user.id).total() > before, "usage charged");

        state.rag.process_document_complete_with_password(
            "final-order2.txt",
            b"INCOME TAX APPEAL\nHeld that the addition cannot stand. Appeal allowed.",
            None, None, None,
            Some("s3://b/NCLT/Delhi/2024/CP-123-2024__ABC_vs_XYZ__2024-07-01__b.pdf".into()),
        ).await.unwrap();
        // Regroup (corpus count changed) then regenerate: only the
        // new order is new since the previous analysis.
        let (status, _) = call("GET",
            format!("{base2}/api/v1/court-cases/search?court=NCLT"),
            llm_tokens.access_token.clone(), None).await;
        assert_eq!(status, 200);
        let (status, body) = call("POST", path2, llm_tokens.access_token, None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["method"], "llm");
        assert_eq!(body["incremental"], true, "{body}");
        assert_eq!(body["new_orders"], 1);
        assert_eq!(body["order_count"], 3);
        assert_eq!(body["documents_included"].as_array().unwrap().len(), 2);
    }

    /// Phase F: alias identifiers stored/searchable, relations on
    /// import, IPAB legacy routing to HC IPD, bad scheme refused.
    #[tokio::test]
    async fn tribunal_aliases_relations_ipab() {
        let (state, token) = crate::state::test_support::test_state(false);
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let call = |method: &str, path: String, body: Option<serde_json::Value>| {
            let (client, token) = (client.clone(), token.clone());
            let method = method.to_string();
            async move {
                let mut req = match method.as_str() {
                    "POST" => client.post(path),
                    _ => client.get(path),
                }
                .bearer_auth(token);
                if let Some(b) = body {
                    req = req.json(&b);
                }
                let resp = req.send().await.unwrap();
                let status = resp.status().as_u16();
                (status, resp.json::<serde_json::Value>().await.unwrap_or_default())
            }
        };

        // ITAT lookup with ack + AY aliases; adapter config in detail.
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/lookup"),
            Some(serde_json::json!({
                "court": "ITAT", "bench": "ITAT:DELHI", "case_type": "ITA",
                "number": "456", "year": 2023,
                "aliases": {"ack_number": "1234-5678", "assessment_year": "2023-24"},
            }))).await;
        assert_eq!(status, 200, "{body}");
        let key = body["case"]["canonical_key"].as_str().unwrap().to_string();
        assert_eq!(key, "ITAT:ITAT:DELHI:ITA:456:2023");
        assert_eq!(body["case"]["aliases"]["ack_number"], "1234-5678");
        assert!(body["identifier_schemes"].as_array().unwrap().iter()
            .any(|s| s["code"] == "ack_number"));
        assert!(body["adapter_note"].as_str().unwrap().contains("acknowledgement"));
        assert!(body["official_deep_link"].as_str().unwrap().contains("case_number=456"),
            "filled template: {body}");

        // Alias search finds it; alias-first lookup returns same case
        // even with a different (wrong) number.
        let (status, body) = call("GET",
            format!("{base}/api/v1/court-cases/search?court=ITAT&alias=12345678"), None).await;
        assert_eq!(status, 200);
        assert_eq!(body["results"].as_array().unwrap().len(), 1);
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/lookup"),
            Some(serde_json::json!({
                "court": "ITAT", "bench": "ITAT:DELHI", "case_type": "ITA",
                "number": "999", "year": 2023,
                "aliases": {"ack_number": "12345678"},
            }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["case"]["canonical_key"], key, "alias hit, no duplicate shell");

        // Unknown scheme refused.
        let (status, _) = call("POST", format!("{base}/api/v1/court-cases/lookup"),
            Some(serde_json::json!({
                "court": "ITAT", "bench": "ITAT:DELHI", "case_type": "ITA", "number": "1", "year": 2023,
                "aliases": {"gstin": "07ABCDE1234F1Z5"},
            }))).await;
        assert_eq!(status, 400);

        // Import adds GSTIN/ARN aliases + appeal_of relation (GSTAT).
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/lookup"),
            Some(serde_json::json!({"court": "GSTAT", "bench": "GSTAT:DELHI",
                "case_type": "Appeal", "number": "7", "year": 2026}))).await;
        assert_eq!(status, 200, "{body}");
        let gkey = body["case"]["canonical_key"].as_str().unwrap().to_string();
        let enc = gkey.replace(':', "%3A");
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/{enc}/import"),
            Some(serde_json::json!({
                "source_url": "https://gst.gov.in/case/7", "status": "Pending",
                "aliases": {"gstin": "07ABCDE1234F1Z5", "arn": "AA0703260012345"},
                "relations": [{"relation": "appeal_of", "case_key": "GSTAT:-:APPEAL:1:2025"}],
            }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["case"]["aliases"]["gstin"], "07ABCDE1234F1Z5");
        assert_eq!(body["case"]["relations"][0]["relation"], "appeal_of");
        // Bad relation kind refused.
        let (status, _) = call("POST", format!("{base}/api/v1/court-cases/{enc}/import"),
            Some(serde_json::json!({
                "source_url": "https://gst.gov.in/case/7",
                "relations": [{"relation": "cousin_of", "case_key": "X"}],
            }))).await;
        assert_eq!(status, 400);

        // IPAB legacy lookup routes to HC-DELHI, legacy number kept.
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/lookup"),
            Some(serde_json::json!({"court": "IPAB", "case_type": "OA",
                "number": "12", "year": 2019}))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["case"]["court_code"], "HC-DELHI");
        assert_eq!(body["case"]["aliases"]["legacy_case_number"], "IPAB OA 12/2019");
    }

    #[tokio::test]
    async fn sync_alerts_proposals_refresh_limit() {
        let (state, admin_token) = crate::state::test_support::test_state(false);
        let (owner, owner_tokens) = state.auth.register("owner@sync.test", "sync-test-password").unwrap();
        let space = state.spaces.create("Chamber", &owner.id, "owner@sync.test").unwrap();
        let matter = state.matters.create("Rao v State", "", "General", "", "owner@sync.test", Some(space.id.clone())).unwrap();
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let call = |method: &str, path: String, token: String, body: Option<serde_json::Value>| {
            let client = client.clone();
            let method = method.to_string();
            async move {
                let mut req = match method.as_str() {
                    "POST" => client.post(path),
                    _ => client.get(path),
                }
                .bearer_auth(token);
                if let Some(b) = body {
                    req = req.json(&b);
                }
                let resp = req.send().await.unwrap();
                let status = resp.status().as_u16();
                (status, resp.json::<serde_json::Value>().await.unwrap_or_default())
            }
        };
        let owner_t = owner_tokens.access_token;

        // Lookup + link + import a next date: proposal + alert appear.
        let (_, body) = call("POST", format!("{base}/api/v1/court-cases/lookup"), owner_t.clone(),
            Some(serde_json::json!({"court": "GSTAT", "bench": "GSTAT:DELHI", "case_type": "Appeal", "number": "9", "year": 2026}))).await;
        let key = body["case"]["canonical_key"].as_str().unwrap().to_string();
        let enc = key.replace(':', "%3A");
        let (status, _) = call("POST", format!("{base}/api/v1/matters/{}/court-case-link", matter.id),
            owner_t.clone(), Some(serde_json::json!({"canonical_key": key}))).await;
        assert_eq!(status, 200);
        let (status, _) = call("POST", format!("{base}/api/v1/court-cases/{enc}/import"), owner_t.clone(),
            Some(serde_json::json!({
                "source_url": "https://gst.gov.in/case/9", "status": "Pending",
                "next_hearing_date": "2027-02-15",
            }))).await;
        assert_eq!(status, 200);

        let (status, body) = call("GET", format!("{base}/api/v1/court-cases/{enc}/proposals"),
            owner_t.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        let proposals = body.as_array().unwrap();
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0]["proposed_date"], "2027-02-15");
        assert_eq!(proposals[0]["status"], "pending");
        let pid = proposals[0]["id"].as_str().unwrap().to_string();
        // Admin non-member sees no proposals/alerts (no bypass).
        let (_, body) = call("GET", format!("{base}/api/v1/court-cases/{enc}/proposals"),
            admin_token.clone(), None).await;
        assert_eq!(body.as_array().unwrap().len(), 0);
        let (_, body) = call("GET", format!("{base}/api/v1/court-cases/alerts"), owner_t.clone(), None).await;
        assert!(body["count"].as_u64().unwrap() >= 2, "{body}");
        let (_, body) = call("GET", format!("{base}/api/v1/court-cases/alerts"), admin_token.clone(), None).await;
        assert_eq!(body["count"], 0);

        // Confirm creates exactly one hearing; re-confirm is
        // idempotent (same hearing, no duplicate).
        assert_eq!(state.cases.list_hearings(&matter.id).len(), 0);
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/proposals/{pid}/confirm"),
            owner_t.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        let hearing_id = body["hearing_id"].as_str().unwrap().to_string();
        let hearings = state.cases.list_hearings(&matter.id);
        assert_eq!(hearings.len(), 1);
        assert_eq!(hearings[0].hearing_at.to_rfc3339(), "2027-02-15T05:00:00+00:00");
        assert_eq!(hearings[0].source.as_deref(), Some("court-sync"));
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/proposals/{pid}/confirm"),
            owner_t.clone(), None).await;
        assert_eq!(status, 200, "idempotent re-confirm");
        assert_eq!(body["hearing_id"], hearing_id);
        assert_eq!(state.cases.list_hearings(&matter.id).len(), 1);

        // New next date -> new proposal; discard writes no hearing.
        let (status, _) = call("POST", format!("{base}/api/v1/court-cases/{enc}/import"), owner_t.clone(),
            Some(serde_json::json!({
                "source_url": "https://gst.gov.in/case/9",
                "next_hearing_date": "2027-03-20",
            }))).await;
        assert_eq!(status, 200);
        let (_, body) = call("GET", format!("{base}/api/v1/court-cases/{enc}/proposals"),
            owner_t.clone(), None).await;
        let pending: Vec<_> = body.as_array().unwrap().iter()
            .filter(|p| p["status"] == "pending").collect();
        assert_eq!(pending.len(), 1);
        let pid2 = pending[0]["id"].as_str().unwrap().to_string();
        let (status, _) = call("POST", format!("{base}/api/v1/court-cases/proposals/{pid2}/discard"),
            owner_t.clone(), None).await;
        assert_eq!(status, 200);
        assert_eq!(state.cases.list_hearings(&matter.id).len(), 1, "discard writes nothing");

        // Refresh: first ok (needs_manual, no portal), second 429.
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/{enc}/refresh"),
            owner_t.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["sync_state"], "needs_manual");
        let (status, _) = call("POST", format!("{base}/api/v1/court-cases/{enc}/refresh"),
            owner_t.clone(), None).await;
        assert_eq!(status, 429);

        // Sync run: admin only; linked case not due (just synced).
        let (status, _) = call("POST", format!("{base}/api/v1/court-cases/sync/run"),
            owner_t.clone(), None).await;
        assert!(status == 401 || status == 403, "non-admin sync run: {status}");
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/sync/run"),
            admin_token.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["due"], 0);
    }
    #[test]
    fn sync_batch_round_robin_capped() {
        use super::{sync_batch, CourtCase};
        let mk = |court: &str, n: usize| CourtCase {
            canonical_key: format!("{court}:{n}"),
            court_code: court.into(),
            ..Default::default()
        };
        let due = vec![mk("NCLT", 1), mk("NCLT", 2), mk("NCLT", 3), mk("ITAT", 1)];
        let batch = sync_batch(due, 3);
        let keys: Vec<&str> = batch.iter().map(|c| c.canonical_key.as_str()).collect();
        assert_eq!(keys, ["ITAT:1", "NCLT:1", "NCLT:2"], "round-robin, capped");
    }

    #[test]
    fn deep_link_template_omitted_without_identity() {
        use super::{deep_link, CourtCase};
        let mut case = CourtCase {
            canonical_key: "K".into(), court_code: "NCLT".into(), ..Default::default()
        };
        let (url, kind) = deep_link(&case).unwrap();
        assert_eq!(kind, "portal_home", "no identity: template omitted, got {url}");
        case.bench_code = Some("NCLT:NEW-DELHI-BENCH".into());
        case.case_type = Some("CP".into());
        case.case_number = Some("123".into());
        case.case_year = Some(2024);
        let (url, kind) = deep_link(&case).unwrap();
        assert_eq!(kind, "portal_search_unverified");
        assert!(url.contains("case_number=123"), "{url}");
        assert!(url.contains("NCLT%3ANEW-DELHI-BENCH"), "bench colon encoded: {url}");
    }

    /// Lookup validation (bench required, number/year/type, CNR
    /// conflict), exact-identity-first over alias, alias merge
    /// gate + visibility, shared-write gate across ALL linked
    /// matters.
    #[tokio::test]
    async fn lookup_validation_alias_and_shared_gate() {
        use super::CourtCase;
        let (state, _admin) = crate::state::test_support::test_state(false);
        let (owner, owner_tokens) = state.auth.register("o@gate.test", "gate-test-password").unwrap();
        let (other, other_tokens) = state.auth.register("x@gate.test", "gate-test-password").unwrap();
        let space = state.spaces.create("Chamber", &owner.id, "o@gate.test").unwrap();
        let matter = state.matters.create("Rao v State", "", "General", "", "o@gate.test", Some(space.id.clone())).unwrap();
        let space2 = state.spaces.create("Other", &other.id, "x@gate.test").unwrap();
        let matter2 = state.matters.create("Other matter", "", "General", "", "x@gate.test", Some(space2.id.clone())).unwrap();
        // Two fresh ITAT cases with ack aliases.
        let now = chrono::Utc::now().to_rfc3339();
        let mk = |key: &str, num: &str, ack: &str| CourtCase {
            canonical_key: key.into(), court_code: "ITAT".into(),
            bench_code: Some("ITAT:DELHI".into()), case_type: Some("ITA".into()),
            case_number: Some(num.into()), case_year: Some(2023),
            status: Some("Pending".into()), next_hearing_date: Some("2027-06-01".into()),
            last_synced_at: Some(now.clone()),
            aliases: std::collections::BTreeMap::from([("ack_number".into(), ack.into())]),
            provenance: serde_json::json!({"imported_by": owner.id}),
            ..Default::default()
        };
        state.court_cases.upsert_shell(mk("ITAT:ITAT:DELHI:ITA:1:2023", "1", "111"));
        state.court_cases.upsert_shell(mk("ITAT:ITAT:DELHI:ITA:2:2023", "2", "222"));
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let call = |method: &str, path: String, token: String, body: Option<serde_json::Value>| {
            let client = client.clone();
            let method = method.to_string();
            async move {
                let mut req = match method.as_str() {
                    "POST" => client.post(path),
                    _ => client.get(path),
                }
                .bearer_auth(token);
                if let Some(b) = body {
                    req = req.json(&b);
                }
                let resp = req.send().await.unwrap();
                let status = resp.status().as_u16();
                (status, resp.json::<serde_json::Value>().await.unwrap_or_default())
            }
        };
        let owner_t = owner_tokens.access_token;
        let other_t = other_tokens.access_token;
        let lookup = format!("{base}/api/v1/court-cases/lookup");

        // Bench required (>1 bench, no CNR) with candidates.
        let (status, body) = call("POST", lookup.clone(), owner_t.clone(),
            Some(serde_json::json!({"court": "ITAT", "case_type": "ITA", "number": "1", "year": 2023}))).await;
        assert_eq!(status, 400);
        assert!(body.to_string().contains("benches; e.g. ITAT:"), "candidates listed: {body}");
        // Number colon / bad year / unregistered type / CNR conflict.
        for bad in [
            serde_json::json!({"court": "ITAT", "bench": "ITAT:DELHI", "case_type": "ITA", "number": "1:2", "year": 2023}),
            serde_json::json!({"court": "ITAT", "bench": "ITAT:DELHI", "case_type": "ITA", "number": "1", "year": 1800}),
            serde_json::json!({"court": "ITAT", "bench": "ITAT:DELHI", "case_type": "NOPE", "number": "1", "year": 2023}),
            serde_json::json!({"court": "NCLT", "cnr": "DLHC010012342027"}),
        ] {
            let (status, _) = call("POST", lookup.clone(), owner_t.clone(), Some(bad)).await;
            assert_eq!(status, 400);
        }
        // Exact identity first: exact case 2 wins over alias ack=111
        // (case 1); conflicting alias kept + noted, not overwritten.
        let (status, body) = call("POST", lookup.clone(), owner_t.clone(),
            Some(serde_json::json!({
                "court": "ITAT", "bench": "ITAT:DELHI", "case_type": "ITA",
                "number": "2", "year": 2023, "aliases": {"ack_number": "111"},
            }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["case"]["canonical_key"], "ITAT:ITAT:DELHI:ITA:2:2023");
        assert_eq!(body["case"]["aliases"]["ack_number"], "222", "existing kept");
        assert!(body["sync_reason"].as_str().unwrap_or("").contains("kept existing"), "{body}");
        // Alias visibility: other user (not importer, not linked) sees none.
        let (status, body) = call("POST", lookup.clone(), other_t.clone(),
            Some(serde_json::json!({
                "court": "ITAT", "bench": "ITAT:DELHI", "case_type": "ITA",
                "number": "2", "year": 2023,
            }))).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["case"]["aliases"], serde_json::json!({}), "aliases hidden");

        // Link case 2 to BOTH matters: neither owner alone may
        // import (editor of every linked Space required).
        let key = "ITAT:ITAT:DELHI:ITA:2:2023";
        for (mid, tok) in [(&matter.id, &owner_t), (&matter2.id, &other_t)] {
            let (status, _) = call("POST", format!("{base}/api/v1/matters/{mid}/court-case-link"),
                tok.clone(), Some(serde_json::json!({"canonical_key": key}))).await;
            assert_eq!(status, 200);
        }
        let import_path = format!("{base}/api/v1/court-cases/{}/import", key.replace(':', "%3A"));
        for tok in [&owner_t, &other_t] {
            let (status, _) = call("POST", import_path.clone(), tok.clone(),
                Some(serde_json::json!({"source_url": "https://itat.gov.in/case/2", "status": "Pending"}))).await;
            assert_eq!(status, 403, "editor of one linked Space is not enough");
        }
        // Lookup alias merge by non-editor-everywhere: skipped + note, lookup ok.
        let (status, body) = call("POST", lookup.clone(), owner_t.clone(),
            Some(serde_json::json!({
                "court": "ITAT", "bench": "ITAT:DELHI", "case_type": "ITA",
                "number": "2", "year": 2023,
                "aliases": {"assessment_year": "2023-24"},
            }))).await;
        assert_eq!(status, 200, "{body}");
        assert!(body["sync_reason"].as_str().unwrap_or("").contains("not merged"), "{body}");
        assert!(state.court_cases.get(key).unwrap().aliases.get("assessment_year").is_none());
        // Refresh also gated.
        let (status, _) = call("POST",
            format!("{base}/api/v1/court-cases/{}/refresh", key.replace(':', "%3A")),
            owner_t.clone(), None).await;
        assert_eq!(status, 403);
    }

    #[tokio::test]
    async fn open_data_ingest_admin_dry_run_then_merge() {
        let (state, admin_token) = crate::state::test_support::test_state(false);
        let (_u, user_tokens) =
            state.auth.register("plain@court.test", "court-test-password").unwrap();
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let payload = serde_json::json!({
            "records_text": "{\"cnr\":\"DLHC010012342024\",\"court\":\"DLHC\",\"title\":\"A vs B\",\"decision_date\":\"2024-05-01\",\"pdf_url\":\"https://example.test/a.pdf\"}\n{\"cnr\":\"MHHC020056782023\",\"pdf_key\":\"orders/secret.pdf\"}",
            "withheld": ["secret.pdf"],
        });
        // Non-admin: 403, nothing ingested.
        let resp = client
            .post(format!("{base}/api/v1/court-cases/open-data/ingest"))
            .bearer_auth(&user_tokens.access_token)
            .json(&payload)
            .send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
        // Admin, dry_run defaults true: counts + attribution, no mutation.
        let resp = client
            .post(format!("{base}/api/v1/court-cases/open-data/ingest"))
            .bearer_auth(&admin_token)
            .json(&payload)
            .send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["dry_run"], true);
        assert_eq!(body["counts"]["new_cases"], 1);
        assert_eq!(body["counts"]["withheld"], 1);
        assert!(body["attribution"].as_str().unwrap().contains("Dattam Labs"));
        assert_eq!(body["license"], "CC-BY-4.0");
        assert!(state.court_cases.get("DLHC010012342024").is_none(), "dry-run mutates nothing");
        // Real merge, then re-merge is all duplicates.
        let mut real = payload.clone();
        real["dry_run"] = serde_json::json!(false);
        for (new_cases, dup) in [(1, 0), (0, 1)] {
            let resp = client
                .post(format!("{base}/api/v1/court-cases/open-data/ingest"))
                .bearer_auth(&admin_token)
                .json(&real)
                .send().await.unwrap();
            let body: serde_json::Value = resp.json().await.unwrap();
            assert_eq!(body["counts"]["new_cases"], new_cases, "{body}");
            assert_eq!(body["counts"]["duplicate_orders"], dup, "{body}");
        }
        assert_eq!(state.court_cases.get("DLHC010012342024").unwrap().documents.len(), 1);
    }

    /// G4+G4b: prefill + fallback chain on lookup/detail, workspace
    /// duplicate check, add-to-workspace receipt (parties, proposal
    /// not silent hearing, sync-watch link), duplicate refused,
    /// viewer/admin-no-bypass gates, tracked stub on a shell.
    #[tokio::test]
    async fn add_to_workspace_prefill_fallback_and_duplicate() {
        let (state, admin_token) = crate::state::test_support::test_state(false);
        let (owner, owner_tokens) =
            state.auth.register("g4-owner@court.test", "court-test-password").unwrap();
        let (viewer, viewer_tokens) =
            state.auth.register("g4-viewer@court.test", "court-test-password").unwrap();
        let space = state.spaces.create("Chamber", &owner.id, "g4-owner@court.test").unwrap();
        state.spaces.upsert_member(&space.id, &viewer.id, "g4-viewer@court.test", "viewer").unwrap();
        // Seed a rich corpus case + a near-match sharing a party.
        for (key, num, pet) in [
            ("NCLT:-:CP:123:2024", "123", "Alpha Ltd"),
            ("NCLT:-:CP:124:2024", "124", "Alpha Ltd"),
        ] {
            state.court_cases.upsert_shell(crate::court_cases::CourtCase {
                canonical_key: key.into(),
                court_code: "NCLT".into(),
                case_type: Some("CP".into()),
                case_number: Some(num.into()),
                case_year: Some(2024),
                title: Some(format!("{pet} vs Beta")),
                petitioners: vec![pet.into()],
                respondents: vec!["Beta".into()],
                advocates: vec!["Meera Shah".into()],
                status: Some("Pending".into()),
                next_hearing_date: Some("2999-01-15".into()),
                filing_date: Some("2024-02-01".into()),
                last_order_date: Some("2024-06-01".into()),
                source: "corpus".into(),
                documents: vec![crate::court_cases::CaseDocument {
                    doc_id: Some("d1".into()),
                    source_uri: "s3://b/x.pdf".into(),
                    order_date: Some("2024-06-01".into()),
                    content_hash: "h1".into(),
                    title: Some("Final order".into()), order_type: None,
                }],
                ..Default::default()
            });
        }
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let call = |path: String, token: String, body: serde_json::Value| {
            let client = client.clone();
            async move {
                let resp = client.post(path).bearer_auth(token).json(&body)
                    .send().await.unwrap();
                let status = resp.status().as_u16();
                (status, resp.json::<serde_json::Value>().await.unwrap_or_default())
            }
        };
        let owner_t = owner_tokens.access_token;
        let viewer_t = viewer_tokens.access_token;
        let key = "NCLT%3A-%3ACP%3A123%3A2024";

        // Detail carries prefill (per-field source/missing) + the
        // 6-step fallback chain with secondary link-outs + near match.
        let resp = client.get(format!("{base}/api/v1/court-cases/{key}"))
            .bearer_auth(&owner_t).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["prefill"]["title"], "Alpha Ltd vs Beta", "{body}");
        assert_eq!(body["prefill"]["petitioners"][0], "Alpha Ltd");
        assert_eq!(body["prefill"]["advocates"][0], "Meera Shah");
        assert_eq!(body["prefill"]["next_hearing_date"], "2999-01-15");
        assert!(body["prefill"]["field_sources"].as_array().unwrap().iter()
            .any(|f| f["field"] == "cnr" && f["missing"] == true), "{body}");
        assert!(body["prefill"]["field_sources"].as_array().unwrap().iter()
            .any(|f| f["field"] == "status" && f["missing"] == false
                && f["source"].as_str().unwrap().contains("Corpus")), "{body}");
        let steps = body["fallback"].as_array().unwrap();
        assert_eq!(steps.len(), 6, "{body}");
        assert_eq!(steps[0]["key"], "db_corpus");
        assert_eq!(steps[0]["status"], "found");
        assert_eq!(steps[1]["key"], "open_data");
        assert_eq!(steps[2]["key"], "cause_lists");
        assert_eq!(steps[3]["key"], "secondary_links");
        let links = steps[3]["links"].as_array().unwrap();
        assert!(links.iter().any(|l| l["url"].as_str().unwrap()
            .contains("judgments.ecourts.gov.in")), "{links:?}");
        assert!(links.iter().any(|l| l["url"].as_str().unwrap()
            .contains("indiankanoon.org/search")), "{links:?}");
        assert!(links.iter().any(|l| l["url"].as_str().unwrap()
            .contains("scholar.google.com")), "{links:?}");
        assert!(steps[3]["near_matches"].as_array().unwrap().iter()
            .any(|m| m["canonical_key"] == "NCLT:-:CP:124:2024"), "{body}");
        assert_eq!(steps[4]["key"], "manual_import");
        assert_eq!(steps[5]["key"], "tracked_stub");
        assert!(!body.to_string().contains("s3://"), "no s3 leak: {body}");

        // Workspace check: no duplicate yet; viewer + admin denied.
        let check = format!("{base}/api/v1/court-cases/{key}/workspace-check");
        let (status, body) = call(check.clone(), owner_t.clone(),
            serde_json::json!({"space_id": space.id})).await;
        assert_eq!(status, 200, "{body}");
        assert!(body["duplicate"].is_null(), "{body}");
        let (status, _) = call(check.clone(), viewer_t.clone(),
            serde_json::json!({"space_id": space.id})).await;
        assert_eq!(status, 403, "viewer cannot add");
        let (status, _) = call(check.clone(), admin_token.clone(),
            serde_json::json!({"space_id": space.id})).await;
        assert_eq!(status, 404, "admin non-member: no bypass");

        // Add: creates matter prefilled, parties imported, hearing
        // PROPOSED (not created), sync watch (link) on, receipt.
        let add = format!("{base}/api/v1/court-cases/{key}/add-to-workspace");
        let (status, body) = call(add.clone(), owner_t.clone(),
            serde_json::json!({"space_id": space.id, "client": "Alpha Ltd"})).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "created");
        assert_eq!(body["sync_watch"], true);
        assert_eq!(body["stub"], false);
        let matter_id = body["matter_id"].as_str().unwrap().to_string();
        assert!(body["imported"].as_array().unwrap().iter()
            .any(|s| s.as_str().unwrap().contains("parties")), "{body}");
        assert!(body["needs_confirm"].as_array().unwrap().iter()
            .any(|s| s.as_str().unwrap().contains("2999-01-15")), "{body}");
        let matter = state.matters.get(&matter_id).unwrap();
        assert_eq!(matter.title, "Alpha Ltd vs Beta");
        assert_eq!(matter.space_id.as_deref(), Some(space.id.as_str()));
        assert!(matter.court.as_deref().unwrap().contains("NCLT")
            || matter.court.as_deref().unwrap().contains("National"), "{matter:?}");
        assert_eq!(matter.stage.as_deref(), Some("Pending"));
        assert!(matter.case_number.as_deref().unwrap().contains("123"));
        let parties = state.cases.list_parties(&matter_id);
        assert_eq!(parties.len(), 2, "{parties:?}");
        assert!(state.cases.list_hearings(&matter_id).is_empty(),
            "next hearing must be a proposal, never silent");
        let props = state.court_cases.proposals_for_case("NCLT:-:CP:123:2024");
        assert_eq!(props.len(), 1);
        assert_eq!(props[0].status, "pending");
        assert_eq!(state.court_cases.links_for("NCLT:-:CP:123:2024").len(), 1);

        // Duplicate canonical in same Space: check flags it, add
        // creates nothing and returns the duplicate receipt.
        let (status, body) = call(check.clone(), owner_t.clone(),
            serde_json::json!({"space_id": space.id})).await;
        assert_eq!(status, 200);
        assert_eq!(body["duplicate"]["matter_id"], matter_id, "{body}");
        let before = state.matters.list().len();
        let (status, body) = call(add.clone(), owner_t.clone(),
            serde_json::json!({"space_id": space.id})).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "duplicate");
        assert_eq!(state.matters.list().len(), before, "no duplicate matter");

        // Existing-matter import is idempotent for parties/proposal.
        let (status, body) = call(add.clone(), owner_t.clone(),
            serde_json::json!({"matter_id": matter_id})).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "updated");
        assert_eq!(state.cases.list_parties(&matter_id).len(), 2);
        assert_eq!(state.court_cases.proposals_for_case("NCLT:-:CP:123:2024").len(), 1);
        assert!(!body["skipped"].as_array().unwrap().is_empty(), "{body}");

        // Tracked stub: lookup shell (no data) -> add creates a
        // stub matter with sync watch; fallback says manual/stub.
        let (status, body) = call(format!("{base}/api/v1/court-cases/lookup"),
            owner_t.clone(),
            serde_json::json!({"court": "GSTAT", "bench": "GSTAT:DELHI",
                "case_type": "Appeal", "number": "9", "year": 2026})).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["fallback"][0]["status"], "missing", "{body}");
        assert_eq!(body["fallback"][5]["key"], "tracked_stub");
        let stub_key = body["case"]["canonical_key"].as_str().unwrap()
            .replace(':', "%3A");
        let (status, body) = call(
            format!("{base}/api/v1/court-cases/{stub_key}/add-to-workspace"),
            owner_t.clone(),
            serde_json::json!({"new_space_name": "Stub chamber"})).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["status"], "created");
        assert_eq!(body["stub"], true);
        assert_eq!(body["sync_watch"], true);
    }
    #[tokio::test]
    async fn search_miss_never_dead_end_user_cases() {
        let (state, token) = crate::state::test_support::test_state(false);
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        for (path, key) in [
            ("/api/v1/court-cases/search?court=HC-BOMBAY&cnr=HCBM020366452026", "HCBM020366452026"),
            ("/api/v1/court-cases/search?court=SC&number=C.A.%20No.-001926-001926%20-%202010", "CA:1926:2010"),
            // CNR authoritative: mismatched court filter must not hide it.
            ("/api/v1/court-cases/search?court=SC&cnr=HCBM020366452026", "HCBM020366452026"),
            // Court alias.
            ("/api/v1/court-cases/search?court=bombay&cnr=HCBM020366452026", "HCBM020366452026"),
        ] {
            let resp = client.get(format!("{base}{path}")).bearer_auth(&token).send().await.unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::OK, "{path}");
            let body: serde_json::Value = resp.json().await.unwrap();
            assert!(body["total"].as_u64().unwrap() >= 1, "stub returned: {body}");
            assert!(body.to_string().contains(key), "{body}");
            assert_eq!(body["miss"]["needs_manual"], true, "{body}");
            assert_eq!(body["miss"]["stub"], true, "{body}");
            assert!(!body["miss"]["fallback"].as_array().unwrap().is_empty(), "{body}");
        }
    }

    #[tokio::test]
    async fn summary_stub_sc_200_insufficient_unknown_404() {
        let (state, token) = crate::state::test_support::test_state(false);
        // SC corpus doc under Civil Appeal naming must group onto
        // the lookup key and fill the stub on demand.
        state.rag.process_document_complete_with_password(
            "final-order.txt",
            b"Civil Appeal No. 1926 of 2010\nA vs B\nAppeal dismissed.",
            None, None, None,
            Some("s3://b/Supreme Court/2010/Civil Appeal No. 1926 of 2010__A_vs_B__2010-05-01__x.pdf".into()),
        ).await.unwrap();
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let key = "SC%3ASC%3APB%3ACA%3A1926%3A2010";
        // Search miss creates the stub (user's exact flow).
        let resp = client.get(format!("{base}/api/v1/court-cases/search?court=SC&number=C.A.%20No.-001926-001926%20-%202010"))
            .bearer_auth(&token).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let resp = client.get(format!("{base}/api/v1/court-cases/{key}/summary"))
            .bearer_auth(&token).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "stub summary must not 404");
        let body: serde_json::Value = resp.json().await.unwrap();
        assert!(matches!(body["status"].as_str(), Some("insufficient_data" | "ready")), "{body}");
        if body["status"] == "insufficient_data" {
            assert!(!body["fallback"].as_array().unwrap().is_empty(), "{body}");
        }
        // Corpus merged on demand: POST can now generate.
        let resp = client.post(format!("{base}/api/v1/court-cases/{key}/summary"))
            .bearer_auth(&token).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["status"], "ready", "{body}");
        assert!(!body["citations"].as_array().unwrap().is_empty(), "{body}");
        // Unknown key still 404.
        let resp = client.get(format!("{base}/api/v1/court-cases/NOPE%3A1/summary"))
            .bearer_auth(&token).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn ca1926_decided_2025_found_via_search_header_scan() {
        // Real case: filed 2010, decided 26 Nov 2025. Party-named
        // INSC key carries no case number; header text does.
        // Search (not just lookup/summary) must merge on demand,
        // and candidates are decision-year >= filing year.
        let (state, token) = crate::state::test_support::test_state(false);
        state.rag.process_document_complete_with_password(
            "final-order.txt",
            b"2025 INSC 1234\nIN THE SUPREME COURT OF INDIA\nCIVIL APPELLATE JURISDICTION\nCivil Appeal No. 1926 of 2010\nSri Sivanmalai Subramania Swamy Devasthanam vs Others\nJUDGMENT\nAppeal allowed.",
            None, None, None,
            Some("s3://supreme-court-order-lex/SC/2025/2025-11-26_SRI_SIVANMALAI_v_OTHERS_2025_INSC_1234.pdf".into()),
        ).await.unwrap();
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let resp = reqwest::Client::new()
            .get(format!("{base}/api/v1/court-cases/search?court=SC&bench=SC:PB&case_type=C.A.&number=1926&year=2010"))
            .bearer_auth(&token).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert!(body["total"].as_u64().unwrap() >= 1, "{body}");
        assert!(body.to_string().contains("1926"), "{body}");
        let orders = body["results"][0]["orders_count"].as_u64().unwrap_or(0);
        assert!(orders >= 1, "final order must merge into stub: {body}");
    }

    #[tokio::test]
    async fn ca1926_wrong_filename_chunk_content_merges_final_only() {
        // Judgment chunk exists but under a wrong filename with
        // no case identity in key/title (header scan candidates
        // exclude it: no /SC/ segment). Chunk-content citation
        // search must find it, verify the header, merge final.
        let (state, token) = crate::state::test_support::test_state(false);
        for (name, text, uri) in [
            ("scan.txt",
             "2025 INSC 1407\nIN THE SUPREME COURT OF INDIA\nCIVIL APPELLATE JURISDICTION\nCivil Appeal No. 1926 of 2010\nSivanmalai Subramaniaswamy Devasthanam vs S. Muthusamy Gounder\nJUDGMENT\nAppeal allowed.",
             "s3://misc-bucket/uploads/scan-0001.pdf"),
            // False-merge guard: another case citing 1926/2010.
            ("other.txt",
             "IN THE SUPREME COURT OF INDIA\nCivil Appeal No. 999 of 2020\nX vs Y\nJUDGMENT\nRelied on Civil Appeal No. 1926 of 2010.",
             "s3://misc-bucket/uploads/scan-0002.pdf"),
            // Interim guard: same citation, interim order.
            ("interim.txt",
             "IN THE SUPREME COURT OF INDIA\nCivil Appeal No. 1926 of 2010\nSivanmalai vs Others\nINTERIM ORDER\nStay granted.",
             "s3://misc-bucket/uploads/scan-0003.pdf"),
        ] {
            state.rag.process_document_complete_with_password(
                name, text.as_bytes(), None, None, None,
                Some(uri.into()),
            ).await.unwrap();
        }
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let resp = reqwest::Client::new()
            .get(format!("{base}/api/v1/court-cases/search?court=SC&bench=SC:PB&case_type=C.A.&number=1926&year=2010"))
            .bearer_auth(&token).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        let hit = &body["results"][0];
        assert_eq!(hit["canonical_key"], "SC:SC:PB:CA:1926:2010", "{body}");
        assert_eq!(hit["orders_count"], 1, "only the verified final order merges: {body}");
        assert_eq!(hit["final_order_found"], true, "{body}");
        assert_eq!(hit["provenance_label"], "Corpus chunk content", "{body}");
        let case = state.court_cases.get("SC:SC:PB:CA:1926:2010").unwrap();
        assert_eq!(case.documents.len(), 1);
        assert_eq!(case.documents[0].order_type.as_deref(), Some("final"));
        assert_eq!(case.aliases.get("insc").map(String::as_str), Some("2025 INSC 1407"));
        assert_eq!(case.provenance["grouped_from"], "chunk-content");
    }

    #[tokio::test]
    async fn interim_orders_private_to_linked_space_only() {
        let (state, admin_token) = crate::state::test_support::test_state(false);
        let (owner, owner_tokens) = state.auth.register("owner@interim.test", "court-test-password").unwrap();
        let (_outsider, outsider_tokens) = state.auth.register("outsider@interim.test", "court-test-password").unwrap();
        let space = state.spaces.create("Chamber", &owner.id, "owner@interim.test").unwrap();
        let matter = state.matters.create("Rao v State", "", "General", "", "owner@interim.test", Some(space.id.clone())).unwrap();
        let base = crate::routes::spawn_test_server(state.clone()).await;
        let client = reqwest::Client::new();
        let call = |method: &str, path: String, token: String, body: Option<serde_json::Value>| {
            let client = client.clone(); let method = method.to_string();
            async move {
                let mut req = match method.as_str() {
                    "POST" => client.post(path), _ => client.get(path),
                }.bearer_auth(token);
                if let Some(b) = body { req = req.json(&b); }
                let resp = req.send().await.unwrap();
                (resp.status().as_u16(), resp.json::<serde_json::Value>().await.unwrap_or_default())
            }
        };
        let owner_t = owner_tokens.access_token;
        let outsider_t = outsider_tokens.access_token;
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/lookup"), owner_t.clone(),
            Some(serde_json::json!({"court": "GSTAT", "bench": "GSTAT:DELHI", "case_type": "Appeal", "number": "9", "year": 2026}))).await;
        assert_eq!(status, 200, "{body}");
        let key = body["case"]["canonical_key"].as_str().unwrap().to_string();
        let enc = key.replace(':', "%3A");
        // Import one interim + one unknown (no type) order.
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/{enc}/import"), owner_t.clone(),
            Some(serde_json::json!({
                "source_url": "https://gst.gov.in/case/9", "status": "Pending",
                "orders": [
                    {"order_date": "2027-01-10", "title": "Interim stay order", "order_type": "interim",
                     "source_url": "https://gst.gov.in/orders/interim.pdf"},
                    {"order_date": "2027-01-12", "title": "Order",
                     "source_url": "https://gst.gov.in/orders/plain.pdf"},
                ],
            }))).await;
        assert_eq!(status, 200, "{body}");
        // Not linked yet: even the importer gets the global view.
        assert_eq!(body["orders"].as_array().unwrap().len(), 0, "interim hidden pre-link: {body}");
        assert_eq!(body["final_order_found"], false);
        assert_eq!(body["private_orders_visible"], false);
        assert!(body["sync_reason"].as_str().unwrap_or("").contains("corpus"),
            "skipped-from-corpus receipt: {body}");
        assert_eq!(state.court_cases.ingest_queue().len(), 0, "no corpus enqueue");

        // Global search/detail/summary for outsider + admin: identity
        // + final-not-found only, no interim titles/counts/citations.
        for token in [outsider_t.clone(), admin_token.clone()] {
            let (status, body) = call("GET", format!("{base}/api/v1/court-cases/{enc}"), token.clone(), None).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["orders"].as_array().unwrap().len(), 0, "{body}");
            assert_eq!(body["final_order_found"], false);
            assert!(!body.to_string().contains("Interim stay"), "no interim leak: {body}");
            let (status, body) = call("GET", format!("{base}/api/v1/court-cases/{enc}/summary"), token.clone(), None).await;
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["status"], "insufficient_data", "{body}");
            assert_eq!(body["final_order_found"], false);
            assert_eq!(body["includes_interim"], false);
            assert!(body["citations"].as_array().unwrap().is_empty());
            assert!(!body.to_string().contains("Interim stay"), "{body}");
        }
        let (status, body) = call("GET",
            format!("{base}/api/v1/court-cases/search?court=GSTAT&case_type=Appeal&number=9&year=2026"),
            outsider_t.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["results"][0]["orders_count"], 0, "{body}");
        assert_eq!(body["results"][0]["final_order_found"], false);
        assert!(body["results"][0]["latest_order"].is_null(), "{body}");
        assert!(!body.to_string().contains("Interim stay"), "{body}");

        // Link to the owner's Space matter: owner now sees both,
        // labelled interim/private; outsider still does not.
        let (status, body) = call("POST",
            format!("{base}/api/v1/matters/{}/court-case-link", matter.id), owner_t.clone(),
            Some(serde_json::json!({"canonical_key": key}))).await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = call("GET", format!("{base}/api/v1/court-cases/{enc}"), owner_t.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["orders"].as_array().unwrap().len(), 2, "{body}");
        assert_eq!(body["private_orders_visible"], true);
        assert_eq!(body["final_order_found"], false);
        assert!(body["orders"].as_array().unwrap().iter()
            .all(|o| o["private"] == true && o["order_type"] != "final"), "{body}");
        let (status, body) = call("GET", format!("{base}/api/v1/court-cases/{enc}"), outsider_t.clone(), None).await;
        assert_eq!(status, 200);
        assert_eq!(body["orders"].as_array().unwrap().len(), 0, "outsider after link: {body}");
    }
}
