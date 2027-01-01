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
//! a delta ONLY from order-PDF links naming the case (CNR, or
//! number+year) — never status/next-date labels off a homepage,
//! which describe some other case or none. A PDF response counts
//! only when its URL names the case. Anything else is
//! NeedsManual — the honest outcome for captcha-gated portals
//! (eCourts HC services included), never a guessed status.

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
    /// User id who imported/refreshed (provenance importer).
    #[serde(default)]
    pub actor: Option<String>,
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
    // No userinfo (https://nclt.gov.in@evil/ trick), no non-443
    // port (SSRF to alternate services on an official host).
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    if u.port().is_some_and(|p| p != 443) {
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

/// Public https URL safe to fetch/link out to off the court
/// allowlist (operator open-data index, dataset pdf_url): https,
/// no userinfo, port 443/absent, host not loopback/private/
/// link-local/localhost. DNS names resolving private are the
/// residual (admin-only fetch; redirects are not followed).
pub fn public_https_url(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url.trim()) else { return false };
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    if u.port().is_some_and(|p| p != 443) {
        return false;
    }
    let Some(host) = u.host_str() else { return false };
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(ip) => {
                !(ip.is_private() || ip.is_loopback() || ip.is_link_local()
                    || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast())
            }
            std::net::IpAddr::V6(ip) => {
                !(ip.is_loopback() || ip.is_unspecified() || ip.is_multicast()
                    || (ip.segments()[0] & 0xfe00) == 0xfc00
                    || (ip.segments()[0] & 0xffc0) == 0xfe80)
            }
        };
    }
    let h = host.to_lowercase();
    h.contains('.') && h != "localhost" && !h.ends_with(".local")
        && !h.ends_with(".internal")
}

/// Stricter check for URLs WE fetch (portal + every redirect hop
/// + order links): https, allowlisted host only, no userinfo,
/// port 443/absent.
pub fn validate_fetch_url(url: &str) -> bool {
    official_https_url(url)
        && host_of(url).is_some_and(|h| allowlisted_host(&h))
}

/// Does this URL name the case (CNR, or number AND year)?
pub fn url_names_case(url: &str, case: &CourtCase) -> bool {
    let u = url.to_lowercase();
    case.cnr.as_ref().is_some_and(|c| u.contains(&c.to_lowercase()))
        || match (&case.case_number, case.case_year) {
            (Some(n), Some(y)) => u.contains(n.as_str()) && u.contains(&y.to_string()),
            _ => false,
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

/// Whole-status disposal check on the normalised status, with
/// negation: "Not disposed" / "not yet decided" are pending,
/// "Allowed to file reply" is not a disposal, "Appeal allowed"
/// is. Substring matching got all three wrong.
pub fn is_disposed(status: Option<&str>) -> bool {
    let Some(status) = status else { return false };
    let tokens: Vec<String> = status
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    if tokens.is_empty() {
        return false;
    }
    const END: [&str; 5] = ["disposed", "dismissed", "decided", "closed", "allowed"];
    // Negation anywhere before an end-word kills the match.
    for (i, t) in tokens.iter().enumerate() {
        if t == "not" || t == "never" {
            let rest = &tokens[i + 1..];
            let rest = if rest.first().is_some_and(|x| x == "yet") { &rest[1..] } else { rest };
            if rest.first().is_some_and(|x| END.contains(&x.as_str())) {
                return false;
            }
        }
    }
    let joined = tokens.join(" ");
    if matches!(
        joined.as_str(),
        "allowed" | "appeal allowed" | "petition allowed" | "application allowed"
            | "partly allowed" | "allowed in part" | "appeal dismissed"
            | "petition dismissed" | "application dismissed"
    ) {
        return true;
    }
    // "disposed" as a whole word anywhere ("case disposed of",
    // "disposed on 01-01-2027"); other end-words only leading
    // ("dismissed as withdrawn", "closed") so mid-sentence uses
    // ("allowed to amend", "hearing closed for arguments" is
    // leading-closed only when it IS the status) don't fire.
    tokens.iter().any(|t| t == "disposed")
        || matches!(tokens[0].as_str(), "dismissed" | "decided" | "closed")
}

/// In-memory per-key token: at most one attempt per interval.
pub struct RateLimiter {
    hits: Mutex<HashMap<String, Vec<Instant>>>,
    interval: Duration,
}

impl RateLimiter {
    pub fn new(interval: Duration) -> Self {
        Self { hits: Mutex::new(HashMap::new()), interval }
    }
    /// True (and records the attempt) when fewer than `max`
    /// attempts for `key` fall inside the interval window.
    pub fn allow_up_to(&self, key: &str, max: usize) -> bool {
        let mut hits = self.hits.lock().unwrap();
        let now = Instant::now();
        if hits.len() > 10_000 {
            let interval = self.interval;
            hits.retain(|_, v| v.iter().any(|t| now.duration_since(*t) < interval));
        }
        let entry = hits.entry(key.to_string()).or_default();
        entry.retain(|t| now.duration_since(*t) < self.interval);
        if entry.len() >= max {
            return false;
        }
        entry.push(now);
        true
    }
    /// True (and records the attempt) when allowed (1/window).
    pub fn allow(&self, key: &str) -> bool {
        self.allow_up_to(key, 1)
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

/// Lookup limiter: 60 lookups / minute / user.
pub fn lookup_limiter() -> &'static RateLimiter {
    static L: std::sync::OnceLock<RateLimiter> = std::sync::OnceLock::new();
    L.get_or_init(|| RateLimiter::new(Duration::from_secs(60)))
}

/// Shell-creation limiter: 20 new lookup shells / hour / user
/// (shell spam is shared-state pollution).
pub fn shell_limiter() -> &'static RateLimiter {
    static L: std::sync::OnceLock<RateLimiter> = std::sync::OnceLock::new();
    L.get_or_init(|| RateLimiter::new(Duration::from_secs(3600)))
}

/// Manual-import limiter: 30 imports / minute / user.
pub fn import_limiter() -> &'static RateLimiter {
    static L: std::sync::OnceLock<RateLimiter> = std::sync::OnceLock::new();
    L.get_or_init(|| RateLimiter::new(Duration::from_secs(60)))
}

/// Summary-force limiter: 1 forced regen / minute / user+case.
pub fn summary_force_limiter() -> &'static RateLimiter {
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
    // needs_manual backoff: a captcha wall yesterday is a
    // captcha wall today; don't refetch within 24h.
    if case.last_attempt_outcome.as_deref() == Some("needs_manual") {
        if let Some(t) = case
            .last_attempt_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        {
            if now.signed_duration_since(t.with_timezone(&Utc)).num_hours() < 24 {
                return false;
            }
        }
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
    if !validate_fetch_url(&portal) {
        return needs("registry portal URL is not an allowlisted https URL");
    }
    if !court_limiter().allow(&case.court_code) {
        return FetchOutcome::RateLimited;
    }
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        // Redirects are followed manually, validating every hop
        // (https + allowlist + no userinfo/port) — reqwest's
        // automatic following would chase an open redirect off
        // the allowlist before we ever saw the final URL.
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("JurisVaultAI/1.0 (+https://jurisvault.ai; court-case-sync)")
        .build()
    {
        Ok(c) => c,
        Err(_) => return needs("http client unavailable"),
    };
    let mut url = portal.clone();
    let mut resp = None;
    for _hop in 0..=3 {
        let r = match client.get(&url).send().await {
            Ok(r) => r,
            Err(_) => return needs("public portal fetch failed"),
        };
        if r.status().is_redirection() {
            let Some(loc) = r
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return needs("portal redirect without location");
            };
            let Ok(next) = reqwest::Url::parse(&url).and_then(|b| b.join(loc)) else {
                return needs("portal redirect to an invalid URL");
            };
            if !validate_fetch_url(next.as_str()) {
                return needs("portal redirected off the allowlist");
            }
            url = next.to_string();
            continue;
        }
        resp = Some(r);
        break;
    }
    let Some(mut resp) = resp else {
        return needs("portal redirected too many times");
    };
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
        // A PDF at a generic portal URL is not this case's order.
        if !url_names_case(&url, case) {
            return needs("public PDF URL does not name this case");
        }
        use sha2::{Digest, Sha256};
        let hash = format!("{:x}", Sha256::digest(&body));
        return FetchOutcome::Delta(Box::new(CaseDelta {
            source: "public-orders".into(),
            source_url: Some(url.clone()),
            orders: vec![CaseDocument {
                doc_id: None,
                source_uri: url,
                order_date: None,
                content_hash: hash,
                title: None, order_type: None,
            }],
            ..Default::default()
        }));
    }
    let html = String::from_utf8_lossy(&body).into_owned();
    match parse_public_html(case, &html, &url) {
        Some(delta) => FetchOutcome::Delta(Box::new(delta)),
        None => needs(if captcha_or_login(&html) {
            "official portal requires captcha/login — check it yourself and import"
        } else {
            "no public case data on the portal page — check the official portal and import"
        }),
    }
}

/// Extract a delta from a public page ONLY from order-PDF links
/// naming this case (CNR, or number+year, https allowlisted).
/// Status/next-date labels are never read off a portal page:
/// homepages carry other cases' labels. None (→ NeedsManual) on
/// captcha/login pages or when no such link exists.
pub fn parse_public_html(case: &CourtCase, html: &str, page_url: &str) -> Option<CaseDelta> {
    if captcha_or_login(html) {
        return None;
    }
    let mut orders = Vec::new();
    for href in hrefs(html) {
        if !href.to_lowercase().contains(".pdf") {
            continue;
        }
        if let Ok(u) = reqwest::Url::parse(page_url).and_then(|b| b.join(&href)) {
            // https only, allowlisted, no userinfo/port tricks,
            // and the link itself must name this case.
            if validate_fetch_url(u.as_str()) && url_names_case(u.as_str(), case) {
                use sha2::{Digest, Sha256};
                orders.push(CaseDocument {
                    doc_id: None,
                    source_uri: u.to_string(),
                    order_date: None,
                    // URL hash until the ingest queue fetches bytes.
                    content_hash: format!("{:x}", Sha256::digest(u.as_str().as_bytes())),
                    title: None, order_type: None,
                });
            }
        }
    }
    if orders.is_empty() {
        return None;
    }
    Some(CaseDelta {
        source: "public-orders".into(),
        source_url: Some(page_url.to_string()),
        orders,
        ..Default::default()
    })
}

/// All href values (quoted or unquoted). Byte scan with ASCII
/// case-insensitive matching: lowercasing the page first shifts
/// byte offsets on characters like 'İ' (lowercases to 2 chars)
/// and slicing the original at those offsets panics; an
/// unquoted href must also terminate the scan, not loop.
fn hrefs(html: &str) -> Vec<String> {
    let bytes = html.as_bytes();
    let mut out = Vec::new();
    let mut from = 0usize;
    while from + 5 <= bytes.len() {
        let Some(rel) = bytes[from..]
            .windows(5)
            .position(|w| w.eq_ignore_ascii_case(b"href="))
        else {
            break;
        };
        let mut i = from + rel + 5;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let (start, end) = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let start = i + 1;
            let end = bytes[start..]
                .iter()
                .position(|&b| b == quote)
                .map(|p| start + p)
                .unwrap_or(bytes.len());
            (start, end)
        } else {
            let start = i;
            let end = bytes[start..]
                .iter()
                .position(|&b| b.is_ascii_whitespace() || b == b'>')
                .map(|p| start + p)
                .unwrap_or(bytes.len());
            (start, end)
        };
        if end > start {
            out.push(html[start..end].to_string());
        }
        from = (end + 1).max(from + rel + 5); // always advance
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
    fn public_html_order_links_only_no_homepage_labels() {
        // Homepage labels describe some other case: never read.
        let labels_only = r#"<html><body>CP 123/2024 Case Status: Disposed |
            Next Hearing Date: 15-02-2027</body></html>"#;
        assert!(parse_public_html(&case(), labels_only, "https://nclt.gov.in/").is_none());
        let html = r#"<html><body>Case Status: Disposed |
            <a href="/orders/CP123-2024-order.pdf">Order</a>
            <a href="/orders/CP123-order.pdf">number without year</a>
            <a href="http://nclt.gov.in/orders/CP123-2024.pdf">http dropped</a>
            <a href="https://evil.example.com/CP123-2024.pdf">x</a></body></html>"#;
        let d = parse_public_html(&case(), html, "https://nclt.gov.in/cases").unwrap();
        assert_eq!(d.status, None, "status never from homepage labels");
        assert_eq!(d.next_hearing_date, None);
        assert_eq!(d.orders.len(), 1, "only CNR/number+year https allowlisted links");
        assert!(d.orders[0].source_uri.starts_with("https://nclt.gov.in/"));
        assert!(parse_public_html(&case(), "<p>Welcome</p>", "https://nclt.gov.in/").is_none());
    }

    #[test]
    fn hrefs_unicode_and_unquoted() {
        // 'İ' lowercases to two chars: offset-shifting panic case.
        let html = "<p>İstanbul İİİ</p><a href=/orders/CP123-2024.pdf>o</a>\
                    <a HREF=\"/orders/CP123-2024-b.pdf\">p</a>";
        let d = parse_public_html(&case(), html, "https://nclt.gov.in/cases").unwrap();
        assert_eq!(d.orders.len(), 2, "unquoted + quoted hrefs, no panic/loop");
        assert!(hrefs("<a href=>").is_empty());
        assert!(hrefs("<a href=").is_empty());
    }

    #[test]
    fn disposed_whole_status_negation() {
        for (status, want) in [
            ("Disposed", true), ("disposed of", true),
            ("Case disposed on 01-01-2027", true),
            ("Appeal allowed", true), ("Appeal dismissed", true),
            ("Dismissed as withdrawn", true), ("Closed", true),
            ("Not disposed", false), ("not yet decided", false),
            ("Pending - not decided", false),
            ("Allowed to file reply", false),
            ("Pending", false), ("Part heard", false),
        ] {
            assert_eq!(is_disposed(Some(status)), want, "{status}");
        }
        assert!(!is_disposed(None));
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
        // SSRF shapes: userinfo and non-443 ports rejected.
        assert!(!official_https_url("https://nclt.gov.in@evil.example.com/"));
        assert!(!official_https_url("https://user:pass@nclt.gov.in/"));
        assert!(!official_https_url("https://nclt.gov.in:8443/"));
        assert!(official_https_url("https://nclt.gov.in:443/"));
        // Fetch validation is allowlist-only (gov.in alone is not).
        assert!(validate_fetch_url("https://nclt.gov.in/"));
        assert!(!validate_fetch_url("https://random.gov.in/"));
        assert!(!validate_fetch_url("https://nclt.gov.in@evil.example.com/"));
        // G6: public https (operator fetch / link-out) rejects
        // SSRF shapes even off the court allowlist.
        assert!(public_https_url("https://example.test/index.jsonl"));
        assert!(!public_https_url("https://127.0.0.1/x"));
        assert!(!public_https_url("https://10.0.0.5/x"));
        assert!(!public_https_url("https://169.254.169.254/latest/meta-data"));
        assert!(!public_https_url("https://[::1]/x"));
        assert!(!public_https_url("https://localhost/x"));
        assert!(!public_https_url("https://svc.local/x"));
        assert!(!public_https_url("https://nclt.gov.in@evil.example.com/"));
        assert!(!public_https_url("https://example.test:8443/x"));
        assert!(!public_https_url("javascript:alert(1)"));
        // PDF/order URL must name the case.
        assert!(url_names_case("https://nclt.gov.in/orders/CP123-2024.pdf", &case()));
        assert!(!url_names_case("https://nclt.gov.in/orders/123.pdf", &case()));
        assert!(!url_names_case("https://nclt.gov.in/", &case()));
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
        // needs_manual backoff: no refetch within 24h.
        c.status = Some("Pending".into());
        c.last_attempt_outcome = Some("needs_manual".into());
        c.last_attempt_at = Some("2027-01-01T09:00:00Z".into());
        assert!(!sync_due(&c, now, today), "needs_manual <24h ago");
        c.last_attempt_at = Some("2026-12-31T09:00:00Z".into());
        assert!(sync_due(&c, now, today), "needs_manual >24h ago: retry");
    }

    #[test]
    fn rate_limiter() {
        let l = RateLimiter::new(Duration::from_secs(60));
        assert!(l.allow("NCLT"));
        assert!(!l.allow("NCLT"));
        assert!(l.allow("ITAT"));
        let l = RateLimiter::new(Duration::from_secs(60));
        assert!(l.allow_up_to("u", 2) && l.allow_up_to("u", 2));
        assert!(!l.allow_up_to("u", 2));
        assert!(l.allow_up_to("v", 2));
    }
}
