//! Court case sync (Phase C): lookup delta from genuinely public,
//! no-captcha routes only, plus structured manual import (the user
//! checked the official portal themselves). No vendor, no captcha
//! automation, no proxy/session replay: a captcha/login wall or a
//! failed fetch returns `NeedsManual` with the official deep-link
//! and we stop there.
//!
//! Registry reality: portal_url/deep_link are portal homepages, not
//! per-case URLs. The public adapter therefore fetches only the
//! allowlisted portal URL for the case's bench/court and extracts
//! a delta only when the page itself carries explicit case fields
//! (labelled status/next-date, or order-PDF links naming the case)
//! or is itself a public PDF. Anything else is NeedsManual — the
//! honest outcome for captcha-gated portals (eCourts HC services
//! included), never a guessed status.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::court_cases::{CaseDocument, CaseHearing, CourtCase};

/// One delta from a source: only fields the source actually gave.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CaseDelta {
    /// `official-manual` | `public-orders`
    pub source: String,
    pub source_url: Option<String>,
    pub status: Option<String>,
    pub next_hearing_date: Option<String>,
    #[serde(default)]
    pub hearings: Vec<CaseHearing>,
    #[serde(default)]
    pub orders: Vec<CaseDocument>,
    #[serde(default)]
    pub petitioners: Vec<String>,
    #[serde(default)]
    pub respondents: Vec<String>,
    #[serde(default)]
    pub judges: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FetchOutcome {
    Delta(Box<CaseDelta>),
    /// Captcha/login wall, fetch failure, or no case data on the
    /// public page: user checks the official portal and imports.
    NeedsManual { deep_link: Option<String>, reason: String },
    /// Per-court rate limit: not attempted; caller reports stale.
    RateLimited,
}

/// Adapter interface. ManualImport never fetches (delta comes from
/// the user's own official-portal check, validated in routes);
/// PublicOrders fetches allowlisted public URLs only.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CourtSourceAdapter {
    ManualImport,
    PublicOrders,
}

impl CourtSourceAdapter {
    pub fn deep_link(&self, case: &CourtCase) -> Option<String> {
        portal_for(case).map(|(_, deep)| deep)
    }

    pub async fn fetch_public(&self, case: &CourtCase) -> FetchOutcome {
        match self {
            // Manual import has no fetch leg by design.
            CourtSourceAdapter::ManualImport => FetchOutcome::NeedsManual {
                deep_link: self.deep_link(case),
                reason: "manual import: check the official portal and import what it shows".into(),
            },
            CourtSourceAdapter::PublicOrders => fetch_public_orders(case).await,
        }
    }
}

/// (portal_url, deep_link) for the case's bench, else its court.
pub fn portal_for(case: &CourtCase) -> Option<(String, String)> {
    let r = crate::court_registry::registry();
    if let Some(bench) = &case.bench_code {
        if let Some(b) = r.benches.iter().find(|b| &b.code == bench) {
            if let Some(p) = &b.portal_url {
                return Some((p.clone(), b.deep_link.clone().unwrap_or_else(|| p.clone())));
            }
        }
    }
    r.court(&case.court_code).and_then(|c| {
        c.portal_url
            .clone()
            .map(|p| (p.clone(), c.deep_link.clone().unwrap_or(p)))
    })
}

/// Hosts we may fetch: every registry portal/deep-link host.
pub fn allowlisted_host(host: &str) -> bool {
    let host = host.to_lowercase();
    let r = crate::court_registry::registry();
    let urls = r
        .courts
        .iter()
        .flat_map(|c| [c.portal_url.as_deref(), c.deep_link.as_deref()])
        .chain(
            r.benches
                .iter()
                .flat_map(|b| [b.portal_url.as_deref(), b.deep_link.as_deref()]),
        );
    urls.flatten().any(|u| host_of(u).as_deref() == Some(host.as_str()))
}

pub fn host_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url).ok()?.host_str().map(|h| h.to_lowercase())
}

/// Official-ish for manual-import provenance: https on a registry
/// host or an Indian government domain. Anything else is refused,
/// so imported "official" facts cannot cite a random site.
pub fn official_https_url(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url.trim()) else { return false };
    if u.scheme() != "https" {
        return false;
    }
    match u.host_str() {
        Some(h) => {
            let h = h.to_lowercase();
            allowlisted_host(&h) || h.ends_with(".gov.in") || h.ends_with(".nic.in")
        }
        None => false,
    }
}

/// Captcha / login wall detection on fetched HTML. Detection only
/// ever routes to NeedsManual; nothing tries to solve or bypass.
pub fn captcha_or_login(html: &str) -> bool {
    let h = html.to_lowercase();
    h.contains("captcha")
        || h.contains("recaptcha")
        || h.contains("hcaptcha")
        || h.contains("turnstile")
        || h.contains("enter the code")
        || h.contains("type=\"password\"")
        || h.contains("type='password'")
}

/// Fresh = synced within 24h and next hearing not past/unknown
/// (a disposed case needs no next date). Otherwise stale.
pub fn is_stale(case: &CourtCase, now: DateTime<Utc>, today: NaiveDate) -> bool {
    let synced_recently = case
        .last_synced_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .is_some_and(|t| now.signed_duration_since(t.with_timezone(&Utc)).num_hours() < 24);
    if !synced_recently {
        return true;
    }
    if is_disposed(case.status.as_deref()) {
        return false;
    }
    match case
        .next_hearing_date
        .as_deref()
        .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
    {
        Some(d) => d < today,
        None => true,
    }
}

pub fn is_disposed(status: Option<&str>) -> bool {
    status.is_some_and(|s| {
        let s = s.to_lowercase();
        ["disposed", "dismissed", "allowed", "decided", "closed"]
            .iter()
            .any(|k| s.contains(k))
    })
}

/// In-memory per-key token: at most one attempt per interval.
pub struct RateLimiter {
    last: Mutex<HashMap<String, Instant>>,
    interval: Duration,
}

impl RateLimiter {
    pub fn new(interval: Duration) -> Self {
        Self { last: Mutex::new(HashMap::new()), interval }
    }
    /// True (and records the attempt) when allowed.
    pub fn allow(&self, key: &str) -> bool {
        let mut last = self.last.lock().unwrap();
        let now = Instant::now();
        if last.get(key).is_some_and(|t| now.duration_since(*t) < self.interval) {
            return false;
        }
        last.insert(key.to_string(), now);
        true
    }
}

/// Per-court public-fetch limiter: 1 request / 2s / court.
pub fn court_limiter() -> &'static RateLimiter {
    static L: std::sync::OnceLock<RateLimiter> = std::sync::OnceLock::new();
    L.get_or_init(|| RateLimiter::new(Duration::from_secs(2)))
}

/// Manual refresh limiter: 1 refresh / minute / user+case.
pub fn refresh_limiter() -> &'static RateLimiter {
    static L: std::sync::OnceLock<RateLimiter> = std::sync::OnceLock::new();
    L.get_or_init(|| RateLimiter::new(Duration::from_secs(60)))
}

/// Adaptive sync cadence (Phase D): disposed cases stop; a hearing
/// within 7 days (or past/unknown) syncs daily, otherwise weekly.
/// Only linked cases are sync candidates (caller filters).
pub fn sync_due(case: &CourtCase, now: DateTime<Utc>, today: NaiveDate) -> bool {
    if is_disposed(case.status.as_deref()) {
        return false;
    }
    let near_hearing = match case
        .next_hearing_date
        .as_deref()
        .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
    {
        Some(d) => (d - today).num_days() <= 7,
        None => true,
    };
    let interval_hours = if near_hearing { 24 } else { 24 * 7 };
    match case
        .last_synced_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
    {
        Some(t) => {
            now.signed_duration_since(t.with_timezone(&Utc)).num_hours() >= interval_hours
        }
        None => true,
    }
}

const MAX_HTML: usize = 2 * 1024 * 1024;
const MAX_PDF: usize = 25 * 1024 * 1024;

async fn fetch_public_orders(case: &CourtCase) -> FetchOutcome {
    let Some((portal, deep)) = portal_for(case) else {
        return FetchOutcome::NeedsManual {
            deep_link: None,
            reason: "no public portal URL in registry for this court".into(),
        };
    };
    let needs = |reason: &str| FetchOutcome::NeedsManual {
        deep_link: Some(deep.clone()),
        reason: reason.into(),
    };
    if !official_https_url(&portal) {
        return needs("registry portal URL is not an official https URL");
    }
    if !court_limiter().allow(&case.court_code) {
        return FetchOutcome::RateLimited;
    }
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("JurisVaultAI/1.0 (+https://jurisvault.ai; court-case-sync)")
        .build()
    {
        Ok(c) => c,
        Err(_) => return needs("http client unavailable"),
    };
    let mut resp = match client.get(&portal).send().await {
        Ok(r) => r,
        Err(_) => return needs("public portal fetch failed"),
    };
    // Redirects must stay on allowlisted hosts.
    if resp.url().host_str().is_none_or(|h| !allowlisted_host(h)) {
        return needs("portal redirected off the allowlist");
    }
    if !resp.status().is_success() {
        return needs("public portal returned an error status");
    }
    let is_pdf = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.contains("pdf"));
    let cap = if is_pdf { MAX_PDF } else { MAX_HTML };
    let mut body: Vec<u8> = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > cap {
                    return needs("public response over size cap");
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(_) => return needs("public portal fetch failed"),
        }
    }
    if is_pdf || body.starts_with(b"%PDF") {
        use sha2::{Digest, Sha256};
        let hash = format!("{:x}", Sha256::digest(&body));
        return FetchOutcome::Delta(Box::new(CaseDelta {
            source: "public-orders".into(),
            source_url: Some(portal.clone()),
            orders: vec![CaseDocument {
                doc_id: None,
                source_uri: portal,
                order_date: None,
                content_hash: hash,
                title: None,
            }],
            ..Default::default()
        }));
    }
    let html = String::from_utf8_lossy(&body).into_owned();
    match parse_public_html(case, &html, &portal) {
        Some(delta) => FetchOutcome::Delta(Box::new(delta)),
        None => needs(if captcha_or_login(&html) {
            "official portal requires captcha/login — check it yourself and import"
        } else {
            "no public case data on the portal page — check the official portal and import"
        }),
    }
}

/// Extract a delta from a public page ONLY from explicit labelled
/// fields / order links naming this case. None (→ NeedsManual) on
/// captcha/login pages or when the page says nothing about the case.
pub fn parse_public_html(case: &CourtCase, html: &str, page_url: &str) -> Option<CaseDelta> {
    if captcha_or_login(html) {
        return None;
    }
    let text = strip_tags(html);
    let lower = text.to_lowercase();
    // The page must actually mention this case.
    let mentioned = case.cnr.as_ref().is_some_and(|c| lower.contains(&c.to_lowercase()))
        || match (&case.case_type, &case.case_number, case.case_year) {
            (Some(t), Some(n), Some(y)) => {
                lower.contains(&format!("{} {}/{}", t.to_lowercase(), n, y))
                    || lower.contains(&format!("{}-{}/{}", t.to_lowercase(), n, y))
                    || lower.contains(&format!("{} {} of {}", t.to_lowercase(), n, y))
            }
            _ => false,
        };
    if !mentioned {
        return None;
    }
    let status = labelled(&text, &["case status", "status"]);
    let next = labelled(&text, &["next hearing date", "next date", "next hearing"])
        .and_then(|v| parse_date_loose(&v));
    // Order PDF links naming the case (CNR or number in the href).
    let mut orders = Vec::new();
    for href in hrefs(html) {
        let h = href.to_lowercase();
        if !h.contains(".pdf") {
            continue;
        }
        let names_case = case.cnr.as_ref().is_some_and(|c| h.contains(&c.to_lowercase()))
            || case.case_number.as_ref().is_some_and(|n| h.contains(n.as_str()));
        if !names_case {
            continue;
        }
        if let Ok(u) = reqwest::Url::parse(page_url).and_then(|b| b.join(&href)) {
            if u.host_str().is_some_and(allowlisted_host) {
                use sha2::{Digest, Sha256};
                orders.push(CaseDocument {
                    doc_id: None,
                    source_uri: u.to_string(),
                    order_date: None,
                    // URL hash until the ingest queue fetches bytes.
                    content_hash: format!("{:x}", Sha256::digest(u.as_str().as_bytes())),
                    title: None,
                });
            }
        }
    }
    if status.is_none() && next.is_none() && orders.is_empty() {
        return None;
    }
    Some(CaseDelta {
        source: "public-orders".into(),
        source_url: Some(page_url.to_string()),
        status,
        next_hearing_date: next,
        orders,
        ..Default::default()
    })
}

fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// "Label: value" up to the next label-ish break; value capped.
fn labelled(text: &str, labels: &[&str]) -> Option<String> {
    let lower = text.to_lowercase();
    for label in labels {
        if let Some(at) = lower.find(label) {
            let rest = text[at + label.len()..].trim_start_matches([':', '-', ' ']);
            let value: String = rest
                .split(['|', ';'])
                .next()
                .unwrap_or("")
                .chars()
                .take(120)
                .collect();
            let value = value.trim().to_string();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

/// dd-mm-yyyy / dd/mm/yyyy / yyyy-mm-dd anywhere in `v`.
pub fn parse_date_loose(v: &str) -> Option<String> {
    for tok in v.split(|c: char| !(c.is_ascii_digit() || c == '-' || c == '/')) {
        for fmt in ["%Y-%m-%d", "%d-%m-%Y", "%d/%m/%Y"] {
            if let Ok(d) = NaiveDate::parse_from_str(tok, fmt) {
                return Some(d.format("%Y-%m-%d").to_string());
            }
        }
    }
    None
}

fn hrefs(html: &str) -> Vec<String> {
    let lower = html.to_lowercase();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = lower[from..].find("href=") {
        let start = from + at + 5;
        let rest = &html[start..];
        let rest = rest.trim_start();
        let (quote, rest) = match rest.chars().next() {
            Some(q @ ('"' | '\'')) => (q, &rest[1..]),
            _ => continue,
        };
        if let Some(end) = rest.find(quote) {
            out.push(rest[..end].to_string());
            from = start + end;
        } else {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case() -> CourtCase {
        CourtCase {
            canonical_key: "NCLT:NCLT:DELHI:CP:123:2024".into(),
            court_code: "NCLT".into(),
            bench_code: None,
            case_type: Some("CP".into()),
            case_number: Some("123".into()),
            case_year: Some(2024),
            ..Default::default()
        }
    }

    #[test]
    fn captcha_fixture_needs_manual() {
        let html = r#"<html><form>CP 123/2024 Enter captcha <input name="captcha"></form></html>"#;
        assert!(captcha_or_login(html));
        assert!(parse_public_html(&case(), html, "https://nclt.gov.in/").is_none());
        let login = r#"<form><input type="password"></form>"#;
        assert!(captcha_or_login(login));
    }

    #[test]
    fn public_html_labelled_fields_and_order_links() {
        let html = r#"<html><body>CP 123/2024 Case Status: Pending |
            Next Hearing Date: 15-02-2027 |
            <a href="/orders/CP123-2024-order.pdf">Order</a>
            <a href="https://evil.example.com/CP123.pdf">x</a></body></html>"#;
        let d = parse_public_html(&case(), html, "https://nclt.gov.in/cases").unwrap();
        assert_eq!(d.status.as_deref(), Some("Pending"));
        assert_eq!(d.next_hearing_date.as_deref(), Some("2027-02-15"));
        assert_eq!(d.orders.len(), 1, "off-allowlist link dropped");
        assert!(d.orders[0].source_uri.starts_with("https://nclt.gov.in/"));
        // Page not about this case: no delta, never guessed.
        assert!(parse_public_html(&case(), "<p>Welcome</p>", "https://nclt.gov.in/").is_none());
    }

    #[test]
    fn stale_logic() {
        let now: DateTime<Utc> = "2027-01-01T10:00:00Z".parse().unwrap();
        let today = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        let mut c = case();
        assert!(is_stale(&c, now, today), "never synced");
        c.last_synced_at = Some("2027-01-01T09:00:00Z".into());
        assert!(is_stale(&c, now, today), "next hearing unknown");
        c.next_hearing_date = Some("2026-12-01".into());
        assert!(is_stale(&c, now, today), "next hearing past");
        c.next_hearing_date = Some("2027-02-01".into());
        assert!(!is_stale(&c, now, today), "fresh");
        c.last_synced_at = Some("2026-12-30T09:00:00Z".into());
        assert!(is_stale(&c, now, today), "synced >24h ago");
        c.last_synced_at = Some("2027-01-01T09:00:00Z".into());
        c.status = Some("Disposed".into());
        c.next_hearing_date = None;
        assert!(!is_stale(&c, now, today), "disposed needs no next date");
    }

    #[test]
    fn allowlist_and_official_url() {
        assert!(allowlisted_host("nclt.gov.in"));
        assert!(allowlisted_host("hcservices.ecourts.gov.in"));
        assert!(!allowlisted_host("evil.example.com"));
        assert!(official_https_url("https://nclt.gov.in/case/1"));
        assert!(official_https_url("https://delhihighcourt.nic.in/"));
        assert!(!official_https_url("http://nclt.gov.in/"));
        assert!(!official_https_url("https://evil.example.com/"));
        assert!(!official_https_url("not a url"));
    }

    #[test]
    fn sync_due_adaptive() {
        let now: DateTime<Utc> = "2027-01-01T10:00:00Z".parse().unwrap();
        let today = NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
        let mut c = case();
        assert!(sync_due(&c, now, today), "never synced");
        c.last_synced_at = Some("2027-01-01T09:00:00Z".into());
        c.next_hearing_date = Some("2027-01-05".into());
        assert!(!sync_due(&c, now, today), "near hearing, synced 1h ago");
        c.last_synced_at = Some("2026-12-31T09:00:00Z".into());
        assert!(sync_due(&c, now, today), "near hearing, >24h: daily");
        c.next_hearing_date = Some("2027-03-01".into());
        assert!(!sync_due(&c, now, today), "far hearing: weekly, 25h not due");
        c.last_synced_at = Some("2026-12-20T09:00:00Z".into());
        assert!(sync_due(&c, now, today), "far hearing, >7d: due");
        c.status = Some("Disposed".into());
        c.last_synced_at = None;
        assert!(!sync_due(&c, now, today), "disposed stops");
    }

    #[test]
    fn rate_limiter() {
        let l = RateLimiter::new(Duration::from_secs(60));
        assert!(l.allow("NCLT"));
        assert!(!l.allow("NCLT"));
        assert!(l.allow("ITAT"));
    }
}
