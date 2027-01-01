//! Court cases API (Phase B): search + competitor-shaped detail
//! over corpus-grouped cases. Auth required. Corpus case facts are
//! shared read (like Knowledge citations); matter links in the
//! detail are Space-gated with NO admin bypass — a linked matter is
//! shown only to members of its Space.
//!
//! The in-memory store is populated lazily from corpus documents on
//! first use (grouping is idempotent); no PG write happens here.
//! The operator backfill to Postgres is explicit (dry-run counts
//! below first), never automatic at boot.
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

use crate::court_cases::{CourtCase, DocInput, GroupingCounts, SearchQuery};
use crate::error::ApiError;
use crate::state::AppState;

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
        .list_documents()
        .into_iter()
        .filter(|d| d.is_corpus())
        .map(|d| DocInput {
            id: d.id,
            title: d.title,
            source_uri: d.source_uri,
            decided_on: d.meta.decided_on,
        })
        .collect()
}

/// Populate the store from corpus documents once (idempotent
/// grouping, so a repeat call is a no-op in counts).
fn ensure_grouped(state: &AppState) {
    if state.court_cases.is_empty() {
        let docs = corpus_docs(state);
        if !docs.is_empty() {
            state.court_cases.group_documents(&docs);
        }
    }
}

#[derive(Deserialize)]
pub struct SearchParams {
    pub court: Option<String>,
    pub bench: Option<String>,
    pub case_type: Option<String>,
    pub number: Option<String>,
    pub year: Option<i64>,
    pub cnr: Option<String>,
    pub alias: Option<String>,
    pub q: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Serialize)]
pub struct CaseSummary {
    #[serde(flatten)]
    pub case: CourtCase,
    pub orders_count: usize,
    pub official_deep_link: Option<String>,
}

fn deep_link(case: &CourtCase) -> Option<String> {
    let r = crate::court_registry::registry();
    // Phase F: per-case manual-check template when the court has one.
    if let Some(template) = r.court(&case.court_code).and_then(|c| c.deep_link_template.as_ref()) {
        return Some(crate::court_registry::fill_deep_link_template(
            template,
            case.bench_code.as_deref(),
            case.case_type.as_deref(),
            case.case_number.as_deref(),
            case.case_year,
            case.cnr.as_deref(),
        ));
    }
    if let Some(bench) = &case.bench_code {
        if let Some(b) = r.benches.iter().find(|b| &b.code == bench) {
            if b.deep_link.is_some() || b.portal_url.is_some() {
                return b.deep_link.clone().or_else(|| b.portal_url.clone());
            }
        }
    }
    r.court(&case.court_code)
        .and_then(|c| c.deep_link.clone().or_else(|| c.portal_url.clone()))
}

fn summary(mut case: CourtCase) -> CaseSummary {
    let orders_count = case.documents.len();
    let official_deep_link = deep_link(&case);
    case.documents.clear();
    case.hearings.clear();
    CaseSummary { case, orders_count, official_deep_link }
}

pub async fn search(
    AuthUser(_user): AuthUser,
    State(state): State<AppState>,
    Query(p): Query<SearchParams>,
) -> Json<Vec<CaseSummary>> {
    ensure_grouped(&state);
    let hits = state.court_cases.search(&SearchQuery {
        court: p.court,
        bench: p.bench,
        case_type: p.case_type,
        number: p.number,
        year: p.year,
        cnr: p.cnr,
        alias: p.alias,
        q: p.q,
        limit: p.limit.unwrap_or(50),
    });
    Json(hits.into_iter().map(summary).collect())
}

#[derive(Serialize)]
pub struct LinkedMatter {
    pub matter_id: String,
    pub title: String,
    pub space_id: Option<String>,
}

/// Competitor-shaped detail: case header, orders timeline sorted
/// by date, hearingHistory, provenance, official deep-link.
#[derive(Serialize)]
pub struct CaseDetail {
    pub case: CourtCase,
    pub orders: Vec<crate::court_cases::CaseDocument>,
    #[serde(rename = "hearingHistory")]
    pub hearing_history: Vec<crate::court_cases::CaseHearing>,
    pub provenance: serde_json::Value,
    pub official_deep_link: Option<String>,
    pub last_synced_at: Option<String>,
    pub linked_matters: Vec<LinkedMatter>,
    /// fresh | stale | needs_manual (Phase C lookup/sync state).
    pub sync_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_reason: Option<String>,
    /// Phase F adapter config for this case's court.
    pub identifier_schemes: Vec<crate::court_registry::IdentifierScheme>,
    pub adapter_note: Option<String>,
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
    let orders = std::mem::take(&mut case.documents);
    let hearing_history = std::mem::take(&mut case.hearings);
    // Linked matters: Space members only, no admin bypass. A link
    // whose matter/space the caller cannot see is omitted entirely.
    let roles = state.spaces.roles_for(&user.id);
    let linked_matters = state
        .court_cases
        .links_for(&canonical_key)
        .into_iter()
        .filter_map(|link| {
            let matter = state.matters.get(&link.matter_id)?;
            let space_id = matter.space_id.clone()?;
            if !roles.contains_key(&space_id) {
                return None;
            }
            Some(LinkedMatter { matter_id: matter.id, title: matter.title, space_id: Some(space_id) })
        })
        .collect();
    let court_row = crate::court_registry::registry().court(&case.court_code);
    CaseDetail {
        identifier_schemes: court_row.map(|c| c.identifier_schemes.clone()).unwrap_or_default(),
        adapter_note: court_row.and_then(|c| c.adapter_note.clone()),
        provenance: case.provenance.clone(),
        official_deep_link: deep_link(&case),
        last_synced_at: case.last_synced_at.clone(),
        case,
        orders,
        hearing_history,
        linked_matters,
        sync_state,
        sync_reason,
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
    if aliases.len() > 16 || aliases.values().any(|v| v.len() > 200) {
        return Err(bad_request("too many aliases".into()));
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
    let case = resolve_lookup(&state, &body)?;
    let now = chrono::Utc::now();
    if !crate::court_sync::is_stale(&case, now, crate::cases::ist_date(now)) {
        return Ok(Json(build_detail(&state, &user, case, Some("fresh"), None)));
    }
    let (case, sync_state, reason) = attempt_public_delta(&state, case).await;
    Ok(Json(build_detail(&state, &user, case, Some(sync_state), reason)))
}

/// Validate the selection against the registry and return the
/// existing case or a fresh shell row.
fn resolve_lookup(state: &AppState, body: &LookupRequest) -> Result<CourtCase, ApiError> {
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
    let detected = cnr.as_deref().and_then(|c| reg.detect_cnr(c));
    let court = body
        .court
        .clone()
        .filter(|c| !c.trim().is_empty())
        .or_else(|| detected.as_ref().map(|d| d.court.clone()));
    let bench = body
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
    let number = body.number.clone().filter(|n| !n.trim().is_empty());
    if cnr.is_none() && (body.case_type.is_none() || number.is_none() || body.year.is_none()) {
        return Err(bad_request(
            "lookup needs a CNR or case type + number + year".into(),
        ));
    }
    // DB first: alias identifier hit, then exact search, before
    // creating a shell. Aliases/relations supplied are merged in.
    let apply = |case: CourtCase| -> CourtCase {
        let mut case = case;
        if !aliases.is_empty() {
            if let Some(updated) = state.court_cases.set_aliases(&case.canonical_key, &aliases) {
                case = updated;
            }
        }
        if !relations.is_empty() {
            if let Some(updated) = state.court_cases.add_relations(&case.canonical_key, &relations) {
                case = updated;
            }
        }
        case
    };
    for value in aliases.values() {
        if let Some(hit) = state.court_cases.find_by_alias(Some(&court), value) {
            return Ok(apply(hit));
        }
    }
    let hits = state.court_cases.search(&SearchQuery {
        court: Some(court.clone()),
        bench: bench.clone(),
        case_type: body.case_type.clone(),
        number: number.clone(),
        year: body.year,
        cnr: cnr.clone(),
        alias: None,
        q: None,
        limit: 1,
    });
    if let Some(hit) = hits.into_iter().next() {
        return Ok(apply(hit));
    }
    let key = crate::court_cases::canonical_key(
        &court,
        bench.as_deref(),
        body.case_type.as_deref(),
        number.as_deref(),
        body.year,
        cnr.as_deref(),
    );
    let (shell, _) = state.court_cases.upsert_shell(CourtCase {
        canonical_key: key,
        court_code: court,
        bench_code: bench,
        case_type: body.case_type.clone(),
        case_number: number.map(|n| {
            let n = n.trim().trim_start_matches('0');
            if n.is_empty() { "0".to_string() } else { n.to_string() }
        }),
        case_year: body.year.or_else(|| cnr.as_ref().and_then(|c| c[12..16].parse().ok())),
        cnr,
        source: "user-lookup".to_string(),
        provenance: serde_json::json!({"grouped_from": "user-lookup"}),
        ..Default::default()
    });
    Ok(apply(shell))
}

/// Attempt the public delta for a stale/miss case and merge it.
/// Returns (case, sync_state, reason).
pub(crate) async fn attempt_public_delta(
    state: &AppState,
    case: CourtCase,
) -> (CourtCase, &'static str, Option<String>) {
    use crate::court_sync::{CourtSourceAdapter, FetchOutcome};
    match CourtSourceAdapter::PublicOrders.fetch_public(&case).await {
        FetchOutcome::Delta(delta) => {
            let now = chrono::Utc::now();
            state.court_cases.apply_delta(
                &case.canonical_key,
                &delta,
                &now.to_rfc3339(),
                &crate::cases::ist_date(now).format("%Y-%m-%d").to_string(),
            );
            let case = state.court_cases.get(&case.canonical_key).unwrap_or(case);
            (case, "fresh", None)
        }
        FetchOutcome::NeedsManual { reason, .. } => (case, "needs_manual", Some(reason)),
        FetchOutcome::RateLimited => (
            case,
            "stale",
            Some("public portal rate limit — try again shortly".into()),
        ),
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
/// themselves. Space-editor/owner when the case is linked to a
/// matter, else any authenticated user. No admin bypass: an admin
/// who is not an editor of a linked Space is denied like anyone.
pub async fn import_manual(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(canonical_key): Path<String>,
    Json(body): Json<ImportRequest>,
) -> Result<Json<CaseDetail>, ApiError> {
    ensure_grouped(&state);
    let case = state
        .court_cases
        .get(&canonical_key)
        .ok_or_else(|| not_found("court case not found"))?;
    let links = state.court_cases.links_for(&canonical_key);
    if !links.is_empty() {
        let roles = state.spaces.roles_for(&user.id);
        let editor = links.iter().any(|l| {
            state.matters.get(&l.matter_id).is_some_and(|m| {
                m.space_id.as_ref().is_some_and(|sid| {
                    roles.get(sid).is_some_and(|r| crate::spaces::role_can_edit(r))
                })
            })
        });
        if !editor {
            return Err(forbidden(
                "this case is linked to a workspace — only its Space editors can import updates",
            ));
        }
    }
    if !crate::court_sync::official_https_url(&body.source_url) {
        return Err(bad_request(
            "source_url must be an https official court URL (registry or .gov.in/.nic.in host)".into(),
        ));
    }
    if body.hearings.len() > 200 || body.orders.len() > 200 {
        return Err(bad_request("at most 200 hearings and 200 orders per import".into()));
    }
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
        orders.push(crate::court_cases::CaseDocument {
            doc_id: None,
            source_uri,
            order_date,
            content_hash: hash,
            title: o.title.clone().map(|t| t.trim().chars().take(300).collect()),
        });
    }
    let delta = crate::court_sync::CaseDelta {
        source: "official-manual".to_string(),
        source_url: Some(body.source_url.clone()),
        status,
        next_hearing_date: valid_date("next_hearing_date", &body.next_hearing_date)?,
        hearings,
        orders,
        petitioners: body.petitioners,
        respondents: body.respondents,
        judges: vec![],
    };
    let relations = validate_aliases_relations(&case.court_code, &body.aliases, &body.relations)?;
    let now = chrono::Utc::now();
    state.court_cases.apply_delta(
        &canonical_key,
        &delta,
        &now.to_rfc3339(),
        &crate::cases::ist_date(now).format("%Y-%m-%d").to_string(),
    );
    if !body.aliases.is_empty() {
        state.court_cases.set_aliases(&canonical_key, &body.aliases);
    }
    if !relations.is_empty() {
        state.court_cases.add_relations(&canonical_key, &relations);
    }
    let case = state.court_cases.get(&canonical_key).unwrap_or(case);
    Ok(Json(build_detail(&state, &user, case, Some("fresh"), None)))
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
}

fn analysis_of(case: &CourtCase, cached: bool) -> Option<CaseAnalysis> {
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
        latest_order_hash: crate::court_cases::latest_order_hash(case),
    })
}

/// GET /court-cases/{key}/summary — cached analysis or 404.
pub async fn get_summary(
    AuthUser(_user): AuthUser,
    State(state): State<AppState>,
    Path(canonical_key): Path<String>,
) -> Result<Json<CaseAnalysis>, ApiError> {
    ensure_grouped(&state);
    let case = state
        .court_cases
        .get(&canonical_key)
        .ok_or_else(|| not_found("court case not found"))?;
    analysis_of(&case, true)
        .map(Json)
        .ok_or_else(|| not_found("no summary generated yet"))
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
    let force = body.map(|Json(b)| b.force).unwrap_or(false);
    let hash = crate::court_cases::latest_order_hash(&case);
    if !force {
        if let (Some(h), Some(cached)) = (&hash, analysis_of(&case, true)) {
            if case.summary_hash.as_deref() == Some(h.as_str()) {
                return Ok(Json(cached));
            }
        }
    }
    // Latest orders with corpus text first (manual-import orders
    // carry no doc_id/text until ingest lands them).
    let mut docs: Vec<_> = case
        .documents
        .iter()
        .filter(|d| d.doc_id.is_some())
        .collect();
    docs.sort_by(|a, b| b.order_date.cmp(&a.order_date));
    let mut texts: Vec<(crate::court_cases::SummaryCitation, String)> = Vec::new();
    for doc in docs.into_iter().take(3) {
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
        return Err(bad_request(
            "no order text on record yet — sync or import an order first, then generate the summary"
                .into(),
        ));
    }
    let citations: Vec<_> = texts.iter().map(|(c, _)| c.clone()).collect();
    let (summary, headnote, key_facts, model, method) = if state.dyn_llm.is_some() {
        // Metered like the order proposal: quota first, usage
        // charged whether or not the answer is used.
        crate::routes::billing::ensure_quota(&state, &user.id)?;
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
                let (s, h, f) = crate::court_summary::extractive_summary(&case, &texts[0].1);
                (s, h, f, None, "extractive")
            }
        }
    } else {
        let (s, h, f) = crate::court_summary::extractive_summary(&case, &texts[0].1);
        (s, h, f, None, "extractive")
    };
    let now = chrono::Utc::now().to_rfc3339();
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
    Ok(Json(analysis_of(&updated, false).unwrap()))
}

// --------------------------------------------------------- Phase D sync ---

/// Manual refresh: public-delta attempt, rate-limited per
/// user+case (1/min). Linked case: Space editor/owner only.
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
    let links = state.court_cases.links_for(&canonical_key);
    if !links.is_empty() {
        let roles = state.spaces.roles_for(&user.id);
        let editor = links.iter().any(|l| {
            state.matters.get(&l.matter_id).is_some_and(|m| {
                m.space_id.as_ref().is_some_and(|sid| {
                    roles.get(sid).is_some_and(|r| crate::spaces::role_can_edit(r))
                })
            })
        });
        if !editor {
            return Err(forbidden(
                "this case is linked to a workspace — only its Space editors can refresh it",
            ));
        }
    }
    if !crate::court_sync::refresh_limiter().allow(&format!("{}:{canonical_key}", user.id)) {
        return Err(legal_rag_common::Error::TooManyRequests(
            "refresh rate limit: one refresh per minute per case".into(),
        )
        .into());
    }
    let (case, sync_state, reason) = attempt_public_delta(&state, case).await;
    Ok(Json(build_detail(&state, &user, case, Some(sync_state), reason)))
}

/// Daily sync core: due linked cases (adaptive cadence, disposed
/// stop) get a public-delta attempt. Corpus facts only — no case
/// data is read or written, so no Space gate applies. Called by
/// the in-app interval hook (main.rs) and the admin endpoint.
pub async fn run_sync_due(state: &AppState) -> serde_json::Value {
    ensure_grouped(state);
    let now = chrono::Utc::now();
    let today = crate::cases::ist_date(now);
    let linked: std::collections::HashSet<String> = state
        .court_cases
        .all_links()
        .into_iter()
        .map(|l| l.case_key)
        .collect();
    let due: Vec<CourtCase> = state
        .court_cases
        .all_cases()
        .into_iter()
        .filter(|c| linked.contains(&c.canonical_key))
        .filter(|c| crate::court_sync::sync_due(c, now, today))
        .collect();
    let (mut fresh, mut needs_manual, mut stale) = (0usize, 0usize, 0usize);
    for case in &due {
        let (_, sync_state, _) = attempt_public_delta(state, case.clone()).await;
        match sync_state {
            "fresh" => fresh += 1,
            "needs_manual" => needs_manual += 1,
            _ => stale += 1,
        }
    }
    serde_json::json!({
        "due": due.len(), "fresh": fresh,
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
    for link in state.court_cases.all_links() {
        let Some(matter) = state.matters.get(&link.matter_id) else { continue };
        let Some(space_id) = &matter.space_id else { continue };
        if !roles.contains_key(space_id) {
            continue;
        }
        for event in state.court_cases.change_events(Some(&link.case_key)) {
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
    out.truncate(100);
    Json(serde_json::json!({ "count": out.len(), "alerts": out }))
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
pub async fn confirm_proposal(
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
    if proposal.status != "pending" {
        return Err(bad_request("proposal already decided".into()));
    }
    let date = chrono::NaiveDate::parse_from_str(&proposal.proposed_date, "%Y-%m-%d")
        .map_err(|_| bad_request("proposal date invalid".into()))?;
    let hearing_at = date.and_hms_opt(5, 0, 0).unwrap().and_utc(); // 10:30 IST
    let now = chrono::Utc::now();
    let hearing = state
        .cases
        .upsert_hearing(crate::cases::Hearing {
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
        })
        .map_err(bad_request)?;
    let decided = state
        .court_cases
        .decide_proposal(&id, "confirmed", Some(hearing.id.clone()))
        .ok_or_else(|| bad_request("proposal already decided".into()))?;
    audit_link(&state, &user, &matter, "Synced hearing confirmed", &proposal.case_key);
    Ok(Json(serde_json::json!({
        "proposal": decided, "hearing_id": hearing.id,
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

/// Backfill dry-run counts over current corpus documents.
/// Mutates nothing; the operator compares counts before any
/// explicit PG backfill run.
pub async fn backfill_dry_run(
    AuthUser(_user): AuthUser,
    State(state): State<AppState>,
) -> Json<GroupingCounts> {
    Json(crate::court_cases::CourtCaseStore::dry_run(&corpus_docs(&state)))
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn search_detail_dry_run_over_grouped_corpus() {
        let (state, token) = crate::state::test_support::test_state(false);
        let mut docs = std::collections::HashMap::new();
        for (id, uri, title) in [
            ("d1", "s3://b/NCLT/Delhi/2024/CP-123-2024__ABC_vs_XYZ__2024-05-01__a.pdf", "order 1"),
            ("d2", "s3://b/NCLT/Delhi/2024/CP-123-2024__ABC_vs_XYZ__2024-06-01__b.pdf", "order 2"),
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
        let base = crate::routes::spawn_test_server(state).await;
        let client = reqwest::Client::new();
        let get = |path: String| {
            let (client, token) = (client.clone(), token.clone());
            async move {
                client.get(path).bearer_auth(token).send().await.unwrap()
            }
        };

        // Unauthenticated: 401.
        let resp = client.get(format!("{base}/api/v1/court-cases/search")).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

        let resp = get(format!(
            "{base}/api/v1/court-cases/search?court=NCLT&case_type=CP&number=123&year=2024"
        )).await;
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body.as_array().unwrap().len(), 1);
        assert_eq!(body[0]["orders_count"], 2);
        let key = body[0]["canonical_key"].as_str().unwrap().to_string();

        let resp = get(format!(
            "{base}/api/v1/court-cases/{}",
            key.replace(':', "%3A")
        )).await;
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["case"]["canonical_key"], key);
        assert_eq!(body["orders"].as_array().unwrap().len(), 2);
        assert_eq!(body["orders"][0]["order_date"], "2024-05-01");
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
            Some(serde_json::json!({"court": "GSTAT", "case_type": "APL", "number": "7", "year": 2026}))).await;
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
    }

    /// Phase E: extractive fallback labelled, cache hit, hash-change
    /// regen, force regen; LLM path metered + quota refusal.
    #[tokio::test]
    async fn summary_cache_fallback_and_llm_quota() {
        let (mut state, token) = crate::state::test_support::test_state(false);
        let report = state
            .rag
            .process_document_complete_with_password(
                "order.txt",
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
        let key = body[0]["canonical_key"].as_str().unwrap().to_string();
        let enc = key.replace(':', "%3A");
        let summary_path = format!("{base}/api/v1/court-cases/{enc}/summary");

        // No summary yet: GET 404. POST with no LLM configured:
        // labelled extractive, citations carry doc + chunk ids.
        let (status, _) = call("GET", summary_path.clone(), token.clone(), None).await;
        assert_eq!(status, 404);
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
                "orders": [{"order_date": "2024-06-01", "title": "Order 2"}],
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
        let (status, _) = call("POST", path2, llm_tokens.access_token,
            Some(serde_json::json!({"force": true}))).await;
        assert_eq!(status, 402, "quota refusal");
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
        assert_eq!(body.as_array().unwrap().len(), 1);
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
                "court": "ITAT", "case_type": "ITA", "number": "1", "year": 2023,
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
            Some(serde_json::json!({"court": "GSTAT", "case_type": "APL", "number": "9", "year": 2026}))).await;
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

        // Confirm creates exactly one hearing; re-confirm refused.
        assert_eq!(state.cases.list_hearings(&matter.id).len(), 0);
        let (status, body) = call("POST", format!("{base}/api/v1/court-cases/proposals/{pid}/confirm"),
            owner_t.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        let hearings = state.cases.list_hearings(&matter.id);
        assert_eq!(hearings.len(), 1);
        assert_eq!(hearings[0].hearing_at.to_rfc3339(), "2027-02-15T05:00:00+00:00");
        assert_eq!(hearings[0].source.as_deref(), Some("court-sync"));
        let (status, _) = call("POST", format!("{base}/api/v1/court-cases/proposals/{pid}/confirm"),
            owner_t.clone(), None).await;
        assert_eq!(status, 400);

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
}
