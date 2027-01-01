//! Court cases API (Phase B): search + competitor-shaped detail
//! over corpus-grouped cases. Auth required. Corpus case facts are
//! shared read (like Knowledge citations); matter links in the
//! detail are Space-gated with NO admin bypass — a linked matter is
//! shown only to members of its Space.
//!
//! The in-memory store is populated lazily from corpus documents on
//! first use (grouping is idempotent); no PG write and no external
//! call happens here. The operator backfill to Postgres is explicit
//! (dry-run counts below first), never automatic at boot.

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
}

pub async fn detail(
    AuthUser(user): AuthUser,
    State(state): State<AppState>,
    Path(canonical_key): Path<String>,
) -> Result<Json<CaseDetail>, ApiError> {
    ensure_grouped(&state);
    let mut case = state
        .court_cases
        .get(&canonical_key)
        .ok_or_else(|| not_found("court case not found"))?;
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
    Ok(Json(CaseDetail {
        provenance: case.provenance.clone(),
        official_deep_link: deep_link(&case),
        last_synced_at: case.last_synced_at.clone(),
        case,
        orders,
        hearing_history,
        linked_matters,
    }))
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
}
