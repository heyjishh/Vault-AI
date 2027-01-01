//! Court registry API (Phase A): the dropdown cascade
//! family → court → bench → case type, plus CNR prefix detection.
//! Auth required; read-only config served from the embedded seed
//! (see crate::court_registry), so it works with or without
//! Postgres. No external calls.

use axum::extract::{Path, Query};
use axum::Json;
use legal_rag_auth::AuthUser;
use serde::Deserialize;

use crate::court_registry::{registry, CnrDetect, Court, CourtBench, CourtCaseType, CourtFamily};
use crate::error::ApiError;

fn not_found(what: &str) -> ApiError {
    legal_rag_common::Error::NotFound(what.to_string()).into()
}

#[derive(Deserialize)]
pub struct CourtsQuery {
    pub family: Option<String>,
    pub q: Option<String>,
}

#[derive(Deserialize)]
pub struct CaseTypesQuery {
    pub court: Option<String>,
    pub bench: Option<String>,
    pub q: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Deserialize)]
pub struct DetectQuery {
    pub cnr: String,
}

pub async fn families(AuthUser(_user): AuthUser) -> Json<Vec<CourtFamily>> {
    Json(registry().families().into_iter().cloned().collect())
}

pub async fn courts(
    AuthUser(_user): AuthUser,
    Query(q): Query<CourtsQuery>,
) -> Json<Vec<Court>> {
    Json(
        registry()
            .courts(q.family.as_deref(), q.q.as_deref())
            .into_iter()
            .cloned()
            .collect(),
    )
}

pub async fn benches(
    AuthUser(_user): AuthUser,
    Path(code): Path<String>,
) -> Result<Json<Vec<CourtBench>>, ApiError> {
    registry()
        .benches(&code)
        .map(|v| Json(v.into_iter().cloned().collect()))
        .ok_or_else(|| not_found("court not found"))
}

pub async fn case_types(
    AuthUser(_user): AuthUser,
    Query(q): Query<CaseTypesQuery>,
) -> Result<Json<Vec<CourtCaseType>>, ApiError> {
    let r = registry();
    if let Some(court) = &q.court {
        if r.court(court).is_none() {
            return Err(not_found("court not found"));
        }
    }
    if let Some(bench) = &q.bench {
        // Active lookup, and the bench must belong to the court
        // asked for — a bench of another court is a 404, not an
        // empty/mixed type list.
        let found = r.benches.iter().find(|b| b.active && &b.code == bench);
        match found {
            None => return Err(not_found("bench not found")),
            Some(b) if q.court.as_deref().is_some_and(|c| b.court != c) => {
                return Err(not_found("bench not found for court"));
            }
            Some(_) => {}
        }
    }
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    Ok(Json(
        r.case_types(q.court.as_deref(), q.bench.as_deref(), q.q.as_deref(), limit)
            .into_iter()
            .cloned()
            .collect(),
    ))
}

/// CNR paste → cascade prefill. 404 when the prefix is not a
/// verified registry prefix (never a guess).
pub async fn detect(
    AuthUser(_user): AuthUser,
    Query(q): Query<DetectQuery>,
) -> Result<Json<CnrDetect>, ApiError> {
    registry()
        .detect_cnr(&q.cnr)
        .map(Json)
        .ok_or_else(|| not_found("CNR prefix not recognised"))
}
