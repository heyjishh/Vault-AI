//! Billing: token-based subscription plans, usage metering, payments.
//!
//! Plans grant a monthly token quota; every metered AI operation (query,
//! research, workflows, ingest) bills its LLM + embedding tokens against
//! the user's current period. Payments run through a pluggable provider:
//! `mock` for development, or a self-hosted **YouPI-PG** UPI gateway
//! (admin-configured) for real INR collection. All state persists to
//! `billing.json` in the data directory (atomic writes on every mutation).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::RwLock;

use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Utc};
use legal_rag_rag::usage::UsageTotals;
use serde::{Deserialize, Serialize};

pub const PERIOD_DAYS: i64 = 30;

/// Mock checkout grants paid plans for ₹0, so it is OFF by default:
/// it needs BOTH the explicit opt-in `LEGAL_RAG_ALLOW_MOCK_CHECKOUT=1`
/// AND the existing non-prod signal `LEGAL_RAG_USE_MOCK_PROVIDERS=1`
/// (mock embeddings/LLM). Either alone does nothing.
pub fn mock_checkout_allowed() -> bool {
    mock_checkout_allowed_from(
        std::env::var("LEGAL_RAG_ALLOW_MOCK_CHECKOUT").ok().as_deref(),
        std::env::var("LEGAL_RAG_USE_MOCK_PROVIDERS").ok().as_deref(),
    )
}

fn mock_checkout_allowed_from(allow_mock: Option<&str>, mock_providers: Option<&str>) -> bool {
    let on = |v: Option<&str>| matches!(v, Some("1") | Some("true") | Some("yes"));
    on(allow_mock) && on(mock_providers)
}

/// Free-plan period: the current calendar month in IST (UTC+5:30, no
/// DST), as UTC instants `[start, end)`. Stable within the month —
/// the old `now - 1 day` start slid every call, so usage older than
/// ~1s read as zero and the free quota never actually bound.
pub fn free_period_bounds(now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
    let ist = Duration::minutes(5 * 60 + 30);
    let local = now + ist;
    let first = NaiveDate::from_ymd_opt(local.year(), local.month(), 1).unwrap();
    let next = if local.month() == 12 {
        NaiveDate::from_ymd_opt(local.year() + 1, 1, 1).unwrap()
    } else {
        NaiveDate::from_ymd_opt(local.year(), local.month() + 1, 1).unwrap()
    };
    let to_utc = |d: NaiveDate| Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0).unwrap()) - ist;
    (to_utc(first), to_utc(next))
}

// ---------------------------------------------------------------- plans

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Plan {
    pub id: String,
    pub name: String,
    /// Price per period in whole INR (0 = free).
    pub price_inr: u64,
    /// Tokens included per period (LLM prompt + completion + embeddings).
    pub monthly_tokens: u64,
    pub features: Vec<String>,
}

pub fn plan_catalog() -> Vec<Plan> {
    vec![
        Plan {
            id: "free".into(),
            name: "Free".into(),
            price_inr: 0,
            monthly_tokens: 50_000,
            features: vec![
                "50,000 tokens / month".into(),
                "Assistant with citations".into(),
                "Vault: personal documents".into(),
                "Community support".into(),
            ],
        },
        Plan {
            id: "basic".into(),
            name: "Basic".into(),
            price_inr: 2_999,
            monthly_tokens: 2_000_000,
            features: vec![
                "2,000,000 tokens / month".into(),
                "Research mode + web evidence".into(),
                "Agent workflows (contract review, due diligence, memos)".into(),
                "Routed Indic OCR (13 languages)".into(),
                "Email support".into(),
            ],
        },
        Plan {
            id: "premium".into(),
            name: "Premium".into(),
            price_inr: 9_999,
            monthly_tokens: 10_000_000,
            features: vec![
                "10,000,000 tokens / month".into(),
                "Everything in Basic".into(),
                "Priority processing".into(),
                "Admin Command Center seats".into(),
                "Priority support".into(),
            ],
        },
    ]
}

pub fn plan_by_id(id: &str) -> Option<Plan> {
    plan_catalog().into_iter().find(|p| p.id == id)
}

// ---------------------------------------------------------------- state

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subscription {
    pub user_id: String,
    pub plan_id: String,
    /// active | cancelled | expired
    pub status: String,
    pub period_start: DateTime<Utc>,
    pub period_end: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsagePeriod {
    pub period_start: DateTime<Utc>,
    pub llm_prompt_tokens: u64,
    pub llm_completion_tokens: u64,
    pub embedding_tokens: u64,
}

impl UsagePeriod {
    pub fn total(&self) -> u64 {
        self.llm_prompt_tokens + self.llm_completion_tokens + self.embedding_tokens
    }
    fn add(&mut self, t: &UsageTotals) {
        self.llm_prompt_tokens += t.llm_prompt_tokens;
        self.llm_completion_tokens += t.llm_completion_tokens;
        self.embedding_tokens += t.embedding_tokens;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Payment {
    pub id: String,
    /// Merchant order id sent to the gateway (`JV-…`).
    pub order_id: String,
    pub user_id: String,
    pub user_email: String,
    pub plan_id: String,
    pub amount_inr: u64,
    /// mock | youpi
    pub provider: String,
    pub provider_payment_id: Option<String>,
    pub checkout_url: Option<String>,
    /// initiated | success | failed | expired | cancelled
    pub status: String,
    /// Bank UTR once the gateway confirms (YouPI webhooks).
    pub utr: Option<String>,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaymentSettings {
    /// mock | youpi
    pub provider: String,
    /// Base URL of the admin's self-hosted YouPI-PG (e.g. https://pay.firm.in).
    pub youpi_base_url: String,
    /// Optional public merchant id (X-Merchant-Id header).
    pub youpi_merchant_id: String,
    /// Webhook HMAC secret configured in YouPI-PG (write-only via API).
    pub youpi_webhook_secret: String,
}

impl Default for PaymentSettings {
    fn default() -> Self {
        Self {
            provider: "mock".into(),
            youpi_base_url: String::new(),
            youpi_merchant_id: String::new(),
            youpi_webhook_secret: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct BillingData {
    subscriptions: HashMap<String, Subscription>,
    usage: HashMap<String, UsagePeriod>,
    payments: Vec<Payment>,
    settings: PaymentSettings,
}

// ---------------------------------------------------------------- store

pub struct BillingStore {
    data: RwLock<BillingData>,
    path: PathBuf,
    /// Webhook SUCCESS events for payments we do not know (C4):
    /// answered 500 so the gateway retries; counted for /health.
    unknown_webhook_successes: std::sync::atomic::AtomicU64,
    /// Postgres writer (RDS). Attached by main.rs; when present,
    /// mutations write through to Postgres and `save()` is a no-op.
    db: std::sync::OnceLock<crate::db::DbWriterHandle>,
}

impl BillingStore {
    /// Load from disk (or start fresh), seeding payment settings from env
    /// on first boot: `LEGAL_RAG_PAYMENT_PROVIDER`, `LEGAL_RAG_YOUPI_URL`,
    /// `LEGAL_RAG_YOUPI_MERCHANT_ID`, `LEGAL_RAG_YOUPI_WEBHOOK_SECRET`.
    pub fn load(path: PathBuf) -> Self {
        let data: BillingData = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let store = Self {
            data: RwLock::new(data),
            path,
            db: std::sync::OnceLock::new(),
            unknown_webhook_successes: std::sync::atomic::AtomicU64::new(0),
        };
        if let Err(e) = store.seed_from_env() {
            tracing::error!(error = %e, "billing settings seed not persisted");
        }
        store
    }

    /// Empty store (no file backing); used with [`Self::restore`]
    /// when the state comes from Postgres.
    pub fn new() -> Self {
        Self {
            data: RwLock::new(BillingData::default()),
            path: PathBuf::new(),
            db: std::sync::OnceLock::new(),
            unknown_webhook_successes: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Replace the in-memory state with rows loaded from Postgres.
    pub fn restore(
        &self,
        subscriptions: std::collections::HashMap<String, Subscription>,
        usage: std::collections::HashMap<String, UsagePeriod>,
        payments: Vec<Payment>,
        settings: PaymentSettings,
    ) {
        let mut data = self.data.write().unwrap();
        data.subscriptions = subscriptions;
        data.usage = usage;
        data.payments = payments;
        data.settings = settings;
    }

    /// Attach the Postgres writer; after this, every mutation is
    /// written through and `save()` stops touching the JSON file.
    pub fn attach_db(&self, handle: crate::db::DbWriterHandle) {
        let _ = self.db.set(handle);
    }

    /// Critical commit under the store lock (C2): callers hold
    /// the data write lock across the ack, so concurrent
    /// mark_paid / set_payment_status / settings updates persist
    /// in lock order and read each other's applied state. With
    /// Postgres, persist FIRST (Err leaves memory untouched);
    /// JSON fallback saves the would-be state first (I10).
    fn commit(
        &self,
        data: &mut BillingData,
        write: crate::db::DbWrite,
        apply: impl FnOnce(&mut BillingData),
    ) -> Result<(), String> {
        if let Some(h) = self.db.get() {
            h.write_critical_sync(write)?;
            apply(data);
            Ok(())
        } else {
            let mut next = data.clone();
            apply(&mut next);
            self.save_json(&next)?;
            *data = next;
            Ok(())
        }
    }

    fn save_json(&self, data: &BillingData) -> Result<(), String> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(data).map_err(|e| e.to_string())?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
        std::fs::rename(tmp, &self.path).map_err(|e| e.to_string())
    }

    pub fn unknown_webhook_successes(&self) -> u64 {
        self.unknown_webhook_successes
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn note_unknown_webhook_success(&self) -> u64 {
        self.unknown_webhook_successes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1
    }

    /// Seed payment settings from env when still on the mock
    /// defaults (same rule `load` always applied). Persists only
    /// when something actually changed; a persist failure
    /// surfaces as Err and leaves settings untouched (I9).
    pub fn seed_from_env(&self) -> Result<(), String> {
        let mut data = self.data.write().unwrap();
        if !(data.settings.provider == "mock"
            && data.settings.youpi_base_url.is_empty()
            && std::env::var("LEGAL_RAG_YOUPI_URL").is_ok())
        {
            return Ok(());
        }
        let mut settings = data.settings.clone();
        settings.provider =
            std::env::var("LEGAL_RAG_PAYMENT_PROVIDER").unwrap_or_else(|_| "youpi".into());
        settings.youpi_base_url = std::env::var("LEGAL_RAG_YOUPI_URL").unwrap_or_default();
        settings.youpi_merchant_id =
            std::env::var("LEGAL_RAG_YOUPI_MERCHANT_ID").unwrap_or_default();
        settings.youpi_webhook_secret = std::env::var("LEGAL_RAG_YOUPI_WEBHOOK_SECRET")
            .unwrap_or_default()
            .trim()
            .to_string();
        let write = crate::db_sql::upsert_billing_settings(&settings);
        self.commit(&mut data, write, move |d| d.settings = settings)
    }

    // ----- subscriptions & quota -----

    /// The user's effective subscription: their paid plan while its period
    /// is live, otherwise an implicit Free subscription.
    fn effective_subscription(&self, data: &BillingData, user_id: &str) -> Subscription {
        let now = Utc::now();
        if let Some(sub) = data.subscriptions.get(user_id) {
            if sub.status == "active" && sub.period_end > now {
                return sub.clone();
            }
        }
        let (period_start, period_end) = free_period_bounds(now);
        Subscription {
            user_id: user_id.to_string(),
            plan_id: "free".into(),
            status: "active".into(),
            period_start,
            period_end,
            updated_at: now,
        }
    }

    pub fn current_plan(&self, user_id: &str) -> (Plan, Subscription) {
        let data = self.data.read().unwrap();
        let sub = self.effective_subscription(&data, user_id);
        let plan = plan_by_id(&sub.plan_id).unwrap_or_else(|| plan_by_id("free").unwrap());
        (plan, sub)
    }

    /// Usage totals for the user's current period (aligned to the
    /// subscription window; resets when a new period begins).
    pub fn usage_of(&self, user_id: &str) -> UsagePeriod {
        let data = self.data.read().unwrap();
        let sub = self.effective_subscription(&data, user_id);
        match data.usage.get(user_id) {
            Some(u) if u.period_start >= sub.period_start - Duration::seconds(1) => u.clone(),
            _ => UsagePeriod { period_start: sub.period_start, ..Default::default() },
        }
    }

    pub fn quota_exceeded(&self, user_id: &str) -> bool {
        let (plan, _) = self.current_plan(user_id);
        self.usage_of(user_id).total() >= plan.monthly_tokens
    }

    /// Bill a completed operation's tokens to the user. The DB
    /// write is a mergeable delta keyed per user (C5), enqueued
    /// while holding the store lock (I7) so delta order matches
    /// mutation order; JSON save failures surface (I10).
    pub fn add_usage(&self, user_id: &str, totals: &UsageTotals) -> Result<(), String> {
        if totals.total() == 0 {
            return Ok(());
        }
        let mut data = self.data.write().unwrap();
        let sub = self.effective_subscription(&data, user_id);
        let period_start = match data.usage.get(user_id) {
            Some(u) if u.period_start >= sub.period_start - Duration::seconds(1) => {
                u.period_start
            }
            _ => sub.period_start,
        };
        let delta = UsagePeriod {
            period_start,
            llm_prompt_tokens: totals.llm_prompt_tokens,
            llm_completion_tokens: totals.llm_completion_tokens,
            embedding_tokens: totals.embedding_tokens,
        };
        let apply = |d: &mut BillingData| {
            let entry = d.usage.entry(user_id.to_string()).or_insert(UsagePeriod {
                period_start,
                ..Default::default()
            });
            if entry.period_start < period_start - Duration::seconds(1) {
                *entry = UsagePeriod { period_start, ..Default::default() };
            }
            entry.add(totals);
        };
        if let Some(h) = self.db.get() {
            apply(&mut data);
            h.enqueue_bulk_keyed(
                &format!("usage:{user_id}"),
                crate::db_sql::add_usage_delta(user_id, &delta),
            );
            Ok(())
        } else {
            let mut next = data.clone();
            apply(&mut next);
            self.save_json(&next)?;
            *data = next;
            Ok(())
        }
    }

    // ----- payments -----

    pub fn create_payment(
        &self,
        user_id: &str,
        email: &str,
        plan: &Plan,
        provider: &str,
    ) -> Result<Payment, String> {
        let id = legal_rag_common::new_id();
        let payment = Payment {
            order_id: format!("JV-{}", &id[..8]),
            id,
            user_id: user_id.to_string(),
            user_email: email.to_string(),
            plan_id: plan.id.clone(),
            amount_inr: plan.price_inr,
            provider: provider.to_string(),
            provider_payment_id: None,
            checkout_url: None,
            status: "initiated".into(),
            utr: None,
            created_at: Utc::now(),
            completed_at: None,
        };
        let mut data = self.data.write().unwrap();
        let write = crate::db_sql::upsert_payment(&payment);
        let out = payment.clone();
        self.commit(&mut data, write, move |d| d.payments.push(payment))?;
        Ok(out)
    }

    pub fn payment_by_id(&self, id: &str) -> Option<Payment> {
        self.data.read().unwrap().payments.iter().find(|p| p.id == id).cloned()
    }

    pub fn payment_id_by_order(&self, order_id: &str) -> Option<String> {
        self.data
            .read()
            .unwrap()
            .payments
            .iter()
            .find(|p| p.order_id == order_id)
            .map(|p| p.id.clone())
    }

    pub fn set_provider_session(
        &self,
        id: &str,
        provider_payment_id: &str,
        checkout_url: &str,
    ) -> Result<(), String> {
        let mut data = self.data.write().unwrap();
        let Some(mut payment) = data.payments.iter().find(|p| p.id == id).cloned() else {
            return Ok(());
        };
        payment.provider_payment_id = Some(provider_payment_id.to_string());
        payment.checkout_url = Some(checkout_url.to_string());
        let write = crate::db_sql::upsert_payment(&payment);
        self.commit(&mut data, write, move |d| {
            if let Some(slot) = d.payments.iter_mut().find(|x| x.id == payment.id) {
                *slot = payment;
            }
        })
    }

    pub fn set_payment_status(&self, id: &str, status: &str) -> Result<(), String> {
        // Lock held across the ack (C2): a concurrent mark_paid
        // either lands first (and this sees "success" and keeps
        // it) or waits and overwrites this status afterwards.
        let mut data = self.data.write().unwrap();
        let Some(mut payment) = data.payments.iter().find(|p| p.id == id).cloned() else {
            return Ok(());
        };
        if payment.status != "success" {
            payment.status = status.to_string();
        }
        let write = crate::db_sql::upsert_payment(&payment);
        self.commit(&mut data, write, move |d| {
            if let Some(slot) = d.payments.iter_mut().find(|x| x.id == payment.id) {
                *slot = payment;
            }
        })
    }

    /// Mark a payment successful and activate/extend the buyer's
    /// subscription for one period. Idempotent; returns the payment.
    /// Payment + subscription + usage reset persist as ONE acked
    /// critical batch before memory changes — a webhook retry after
    /// an Err re-runs cleanly instead of double-extending.
    pub fn mark_paid(
        &self,
        payment_id: &str,
        utr: Option<String>,
    ) -> Result<Option<Payment>, String> {
        // Lock held across the ack (C2): two payments for the same
        // user serialize, so the second extends from the first's
        // applied subscription instead of both extending from the
        // same stale read (one lost period).
        let mut data = self.data.write().unwrap();
        let Some(existing_payment) = data.payments.iter().find(|p| p.id == payment_id) else {
            return Ok(None);
        };
        if existing_payment.status == "success" {
            return Ok(Some(existing_payment.clone()));
        }
        let mut payment = existing_payment.clone();
        payment.status = "success".into();
        payment.completed_at = Some(Utc::now());
        if utr.is_some() {
            payment.utr = utr;
        }
        let now = Utc::now();
        let existing = data.subscriptions.get(&payment.user_id);
        let renewing = matches!(existing, Some(s) if s.plan_id == payment.plan_id && s.period_end > now);
        let (start, end) = if renewing {
            let s = existing.unwrap();
            (s.period_start, s.period_end + Duration::days(PERIOD_DAYS))
        } else {
            (now, now + Duration::days(PERIOD_DAYS))
        };
        let subscription = Subscription {
            user_id: payment.user_id.clone(),
            plan_id: payment.plan_id.clone(),
            status: "active".into(),
            period_start: start,
            period_end: end,
            updated_at: now,
        };
        let usage = UsagePeriod {
            period_start: start,
            ..Default::default()
        };
        let write = crate::db::DbWrite::Batch(vec![
            crate::db_sql::upsert_payment(&payment),
            crate::db_sql::upsert_subscription(&subscription),
            crate::db_sql::upsert_usage(&payment.user_id, &usage),
        ]);
        // Drop any pending bulk usage delta for this user before
        // the critical ack, still under the store lock (C5): it is
        // pre-reset by construction (add_usage enqueues under
        // this same lock), but the critical lane drains before
        // bulk, so left pending it would land after the reset —
        // on renewal period_start is unchanged, so the delta SQL
        // adds it straight back — and post-reset usage would
        // merge into it. The queued bulk job then resolves to
        // nothing, or to a post-reset delta queued after this
        // lock releases. Restored below if the commit fails, so
        // a failed payment loses no usage. (Idempotent retries
        // return above and never drop post-reset usage.)
        let usage_key = format!("usage:{}", payment.user_id);
        let dropped = self.db.get().and_then(|h| h.drop_pending_keyed(&usage_key));
        let out = payment.clone();
        let result = self.commit(&mut data, write, move |d| {
            if let Some(slot) = d.payments.iter_mut().find(|p| p.id == payment.id) {
                *slot = payment.clone();
            }
            d.subscriptions.insert(payment.user_id.clone(), subscription);
            d.usage.insert(payment.user_id.clone(), usage);
        });
        if result.is_err() {
            if let (Some(h), Some(write)) = (self.db.get(), dropped) {
                h.enqueue_bulk_keyed(&usage_key, write);
            }
        }
        result?;
        Ok(Some(out))
    }

    pub fn payments_of(&self, user_id: &str) -> Vec<Payment> {
        let mut payments: Vec<Payment> = self
            .data
            .read()
            .unwrap()
            .payments
            .iter()
            .filter(|p| p.user_id == user_id)
            .cloned()
            .collect();
        payments.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        payments
    }

    // ----- settings -----

    pub fn settings(&self) -> PaymentSettings {
        self.data.read().unwrap().settings.clone()
    }

    pub fn update_settings(&self, settings: PaymentSettings) -> Result<(), String> {
        let mut settings = settings;
        settings.youpi_webhook_secret = settings.youpi_webhook_secret.trim().to_string();
        let mut data = self.data.write().unwrap();
        let write = crate::db_sql::upsert_billing_settings(&settings);
        self.commit(&mut data, write, move |d| d.settings = settings)
    }

    /// Read-modify-write of payment settings under the store lock
    /// (C2 settings order): the blank-secret-keeps-stored rule is
    /// evaluated against the current stored secret, not a stale
    /// snapshot read before another admin's update.
    pub fn update_settings_fields(
        &self,
        provider: String,
        youpi_base_url: String,
        youpi_merchant_id: String,
        youpi_webhook_secret: Option<String>,
    ) -> Result<PaymentSettings, String> {
        let mut data = self.data.write().unwrap();
        let mut settings = data.settings.clone();
        settings.provider = provider;
        settings.youpi_base_url = youpi_base_url.trim().to_string();
        settings.youpi_merchant_id = youpi_merchant_id.trim().to_string();
        if let Some(secret) = youpi_webhook_secret {
            let secret = secret.trim();
            if !secret.is_empty() {
                settings.youpi_webhook_secret = secret.to_string();
            }
        }
        let write = crate::db_sql::upsert_billing_settings(&settings);
        let out = settings.clone();
        self.commit(&mut data, write, move |d| d.settings = settings)?;
        Ok(out)
    }

    // ----- admin overview -----

    pub fn overview(&self, users: &[(String, String, String)]) -> BillingOverview {
        let data = self.data.read().unwrap();
        let now = Utc::now();
        let mut rows = Vec::new();
        let mut active_subs = 0usize;
        let mut mrr_inr = 0u64;
        for (id, email, role) in users {
            let sub = self.effective_subscription(&data, id);
            let plan = plan_by_id(&sub.plan_id).unwrap_or_else(|| plan_by_id("free").unwrap());
            let is_paid = plan.price_inr > 0 && sub.period_end > now;
            if is_paid {
                active_subs += 1;
                mrr_inr += plan.price_inr;
            }
            let usage = match data.usage.get(id) {
                Some(u) if u.period_start >= sub.period_start - Duration::seconds(1) => u.total(),
                _ => 0,
            };
            let spent: u64 = data
                .payments
                .iter()
                .filter(|p| p.user_id == *id && p.status == "success")
                .map(|p| p.amount_inr)
                .sum();
            rows.push(UserBillingRow {
                user_id: id.clone(),
                email: email.clone(),
                role: role.clone(),
                plan_id: plan.id.clone(),
                plan_name: plan.name.clone(),
                subscription_status: if is_paid || plan.id == "free" {
                    "active".into()
                } else {
                    sub.status.clone()
                },
                period_end: sub.period_end,
                tokens_used: usage,
                token_quota: plan.monthly_tokens,
                spent_inr: spent,
            });
        }
        rows.sort_by(|a, b| b.spent_inr.cmp(&a.spent_inr));
        let collected_inr: u64 = data
            .payments
            .iter()
            .filter(|p| p.status == "success")
            .map(|p| p.amount_inr)
            .sum();
        let mut recent: Vec<Payment> = data.payments.clone();
        recent.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        recent.truncate(20);
        BillingOverview {
            total_users: users.len(),
            active_subscriptions: active_subs,
            mrr_inr,
            collected_inr,
            payments_count: data.payments.iter().filter(|p| p.status == "success").count(),
            users: rows,
            recent_payments: recent,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct UserBillingRow {
    pub user_id: String,
    pub email: String,
    pub role: String,
    pub plan_id: String,
    pub plan_name: String,
    pub subscription_status: String,
    pub period_end: DateTime<Utc>,
    pub tokens_used: u64,
    pub token_quota: u64,
    pub spent_inr: u64,
}

#[derive(Debug, Serialize)]
pub struct BillingOverview {
    pub total_users: usize,
    pub active_subscriptions: usize,
    pub mrr_inr: u64,
    pub collected_inr: u64,
    pub payments_count: usize,
    pub users: Vec<UserBillingRow>,
    pub recent_payments: Vec<Payment>,
}

// ---------------------------------------------------------------- YouPI-PG

/// Create a payment session on the admin's self-hosted YouPI-PG gateway.
/// API per the project's OpenAPI spec: `POST /api/v1/payments` returns a
/// hosted `checkoutUrl`; confirmation arrives via HMAC-signed webhook and
/// can also be polled via `GET /api/v1/payments/{id}`.
pub async fn youpi_create_session(
    settings: &PaymentSettings,
    payment: &Payment,
    customer_name: &str,
    customer_email: &str,
) -> Result<(String, String), String> {
    let base = settings.youpi_base_url.trim_end_matches('/');
    if base.is_empty() {
        return Err("YouPI-PG base URL is not configured (admin: Billing settings)".into());
    }
    let client = reqwest::Client::new();
    let mut req = client
        .post(format!("{base}/api/v1/payments"))
        .header("Idempotency-Key", payment.id.clone())
        .json(&serde_json::json!({
            "orderId": payment.order_id,
            "amount": format!("{}.00", payment.amount_inr),
            "currency": "INR",
            "customer": { "name": customer_name, "email": customer_email },
            "description": format!("Juris Vault AI {} plan (monthly)", payment.plan_id),
            "metadata": { "user_id": payment.user_id, "plan_id": payment.plan_id, "payment_id": payment.id },
        }));
    if !settings.youpi_merchant_id.is_empty() {
        req = req.header("X-Merchant-Id", settings.youpi_merchant_id.clone());
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("cannot reach YouPI-PG gateway: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("YouPI-PG rejected the payment session (HTTP {})", resp.status()));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("bad response from YouPI-PG: {e}"))?;
    let payment_id = body
        .get("paymentId")
        .and_then(|v| v.as_str())
        .ok_or("YouPI-PG response missing paymentId")?
        .to_string();
    let checkout_url = body
        .get("checkoutUrl")
        .and_then(|v| v.as_str())
        .ok_or("YouPI-PG response missing checkoutUrl")?
        .to_string();
    Ok((payment_id, checkout_url))
}

/// Poll a payment's status on YouPI-PG; returns the gateway status string
/// (INITIATED/ACTIVE/QUEUED/PROCESSING/SUCCESS/FAILED/EXPIRED/CANCELLED).
pub async fn youpi_get_status(settings: &PaymentSettings, provider_payment_id: &str) -> Result<String, String> {
    let base = settings.youpi_base_url.trim_end_matches('/');
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/api/v1/payments/{provider_payment_id}"))
        .send()
        .await
        .map_err(|e| format!("cannot reach YouPI-PG gateway: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("YouPI-PG status check failed (HTTP {})", resp.status()));
    }
    let body: serde_json::Value = resp.json().await.map_err(|e| format!("bad response: {e}"))?;
    body.get("status")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "YouPI-PG response missing status".to_string())
}

/// Verify a YouPI-PG webhook: `X-Gateway-Signature: sha256=<hex>` where
/// the hex is HMAC-SHA256(webhook_secret, raw_body). Compared in constant
/// time-ish fashion (length check + XOR fold).
pub fn verify_youpi_webhook(secret: &str, raw_body: &[u8], signature_header: &str) -> bool {
    // Trim on check as on save: copy-paste whitespace must not change
    // the HMAC key, and a whitespace-only secret is unset.
    let secret = secret.trim();
    if secret.is_empty() {
        return false; // fail closed: no secret configured, nothing is trusted
    }
    let Some(hex_part) = signature_header.strip_prefix("sha256=") else {
        return false;
    };
    let expected = hmac_sha256_hex(secret.as_bytes(), raw_body);
    if hex_part.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in hex_part.bytes().zip(expected.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Sign a webhook body the way YouPI-PG does (test seam + docs).
pub(crate) fn sign_youpi_webhook(secret: &str, raw_body: &[u8]) -> String {
    format!("sha256={}", hmac_sha256_hex(secret.trim().as_bytes(), raw_body))
}

fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        key_block[..hashed.len()].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let ipad: Vec<u8> = key_block.iter().map(|b| b ^ 0x36).collect();
    let opad: Vec<u8> = key_block.iter().map(|b| b ^ 0x5c).collect();
    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(message);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(inner_hash);
    outer.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> BillingStore {
        BillingStore::new()
    }

    #[test]
    fn catalog_is_sane() {
        let plans = plan_catalog();
        assert_eq!(plans.len(), 3);
        assert_eq!(plans[0].price_inr, 0);
        assert!(plans[1].monthly_tokens > plans[0].monthly_tokens);
        assert!(plans[2].monthly_tokens > plans[1].monthly_tokens);
    }

    #[test]
    fn free_plan_default_and_quota() {
        let s = store();
        let (plan, _) = s.current_plan("u1");
        assert_eq!(plan.id, "free");
        assert!(!s.quota_exceeded("u1"));
        s.add_usage("u1", &UsageTotals { llm_prompt_tokens: 60_000, ..Default::default() }).unwrap();
        assert!(s.quota_exceeded("u1"));
    }

    #[test]
    fn payment_activates_plan_and_resets_usage() {
        let s = store();
        s.add_usage("u1", &UsageTotals { llm_prompt_tokens: 40_000, ..Default::default() }).unwrap();
        let basic = plan_by_id("basic").unwrap();
        let p = s.create_payment("u1", "a@b.c", &basic, "mock").unwrap();
        let paid = s.mark_paid(&p.id, None).unwrap().unwrap();
        assert_eq!(paid.status, "success");
        let (plan, sub) = s.current_plan("u1");
        assert_eq!(plan.id, "basic");
        assert!(sub.period_end > Utc::now());
        assert_eq!(s.usage_of("u1").total(), 0, "usage resets on plan activation");
        // Idempotent.
        assert!(s.mark_paid(&p.id, None).unwrap().is_some());
    }

    #[test]
    fn hmac_matches_known_vector() {
        // RFC 4231 test case 2.
        let hex = hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert!(verify_youpi_webhook(
            "Jefe",
            b"what do ya want for nothing?",
            "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        ));
        assert!(!verify_youpi_webhook("Jefe", b"tampered", "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"));
    }

    #[test]
    fn mock_checkout_requires_both_opt_ins() {
        assert!(!mock_checkout_allowed_from(None, None));
        assert!(!mock_checkout_allowed_from(Some("1"), None));
        assert!(!mock_checkout_allowed_from(None, Some("1")));
        assert!(!mock_checkout_allowed_from(Some("0"), Some("1")));
        assert!(mock_checkout_allowed_from(Some("1"), Some("true")));
    }

    #[test]
    fn webhook_rejects_empty_secret_and_bad_signature() {
        assert!(!verify_youpi_webhook("", b"{}", "sha256=abc"));
        // Whitespace-only is unset, even with a signature made from it.
        let sig = format!("sha256={}", hmac_sha256_hex(b"   ", b"{}"));
        assert!(!verify_youpi_webhook("   ", b"{}", &sig));
        // Surrounding whitespace on a real secret is ignored on check.
        let sig = format!("sha256={}", hmac_sha256_hex(b"s3cret", b"{}"));
        assert!(verify_youpi_webhook("  s3cret \n", b"{}", &sig));
        assert!(!verify_youpi_webhook("s3cret", b"{}", ""));
        assert!(!verify_youpi_webhook("s3cret", b"{}", "sha256=deadbeef"));
    }

    #[test]
    fn free_period_is_calendar_month_ist() {
        // 2026-01-31 18:29 UTC = 23:59 IST, still January.
        let (start, end) = free_period_bounds("2026-01-31T18:29:00Z".parse().unwrap());
        assert_eq!(start.to_rfc3339(), "2025-12-31T18:30:00+00:00");
        assert_eq!(end.to_rfc3339(), "2026-01-31T18:30:00+00:00");
        // 18:30 UTC = 2026-02-01 00:00 IST: new period.
        let (start2, end2) = free_period_bounds("2026-01-31T18:30:00Z".parse().unwrap());
        assert_eq!(start2, end);
        assert_eq!(end2.to_rfc3339(), "2026-02-28T18:30:00+00:00");
        // December rolls into January.
        let (_, end3) = free_period_bounds("2026-12-15T00:00:00Z".parse().unwrap());
        assert_eq!(end3.to_rfc3339(), "2026-12-31T18:30:00+00:00");
    }

    #[test]
    fn free_usage_stays_in_stable_month_period() {
        let s = store();
        let (_, sub) = s.current_plan("u1");
        let (start, end) = free_period_bounds(Utc::now());
        assert_eq!(sub.period_start, start);
        assert_eq!(sub.period_end, end);
        s.add_usage("u1", &UsageTotals { llm_prompt_tokens: 60_000, ..Default::default() }).unwrap();
        assert_eq!(s.usage_of("u1").total(), 60_000);
        assert!(s.quota_exceeded("u1"));
        // Period does not slide between calls.
        assert_eq!(s.current_plan("u1").1.period_start, start);
    }

    #[test]
    fn plan_not_granted_without_verified_payment() {
        let s = store();
        let premium = plan_by_id("premium").unwrap();
        let p = s.create_payment("u1", "a@b.c", &premium, "youpi").unwrap();
        assert_eq!(s.current_plan("u1").0.id, "free", "initiated payment grants nothing");
        s.set_payment_status(&p.id, "failed").unwrap();
        assert_eq!(s.current_plan("u1").0.id, "free", "failed payment grants nothing");
    }

    #[test]
    fn concurrent_mark_paid_two_payments_extend_twice() {
        let store = std::sync::Arc::new(store());
        let basic = plan_by_id("basic").unwrap();
        let p1 = store.create_payment("u1", "a@b.c", &basic, "mock").unwrap();
        let p2 = store.create_payment("u1", "a@b.c", &basic, "mock").unwrap();
        let (handle, mut rx) = crate::db::DbWriterHandle::test_pair(8, 8);
        store.attach_db(handle);
        let s1 = store.clone();
        let id1 = p1.id.clone();
        let t1 = std::thread::spawn(move || s1.mark_paid(&id1, None));
        let s2 = store.clone();
        let id2 = p2.id.clone();
        let t2 = std::thread::spawn(move || s2.mark_paid(&id2, None));
        // Gate acks: collect the first job, give the second caller a
        // chance to queue too, then ack in arrival order. Without
        // the store lock held across the ack both callers read the
        // same pre-payment subscription and extend only once.
        let job1 = rx.critical.blocking_recv().expect("first mark_paid job");
        std::thread::sleep(std::time::Duration::from_millis(150));
        let job2 = rx.critical.try_recv().ok();
        let crate::db::CriticalJob::Write { ack, .. } = job1 else { panic!("write job") };
        let _ = ack.send(Ok(()));
        let job2 = match job2 {
            Some(j) => j,
            None => rx.critical.blocking_recv().expect("second mark_paid job"),
        };
        let crate::db::CriticalJob::Write { ack, .. } = job2 else { panic!("write job") };
        let _ = ack.send(Ok(()));
        t1.join().unwrap().unwrap().unwrap();
        t2.join().unwrap().unwrap().unwrap();
        let (_, sub) = store.current_plan("u1");
        assert!(
            sub.period_end > sub.period_start + Duration::days(2 * PERIOD_DAYS - 1),
            "two payments must extend twice: {} -> {}",
            sub.period_start, sub.period_end
        );
    }

    #[test]
    fn failed_status_cannot_overwrite_concurrent_success() {
        let store = std::sync::Arc::new(store());
        let basic = plan_by_id("basic").unwrap();
        let p = store.create_payment("u1", "a@b.c", &basic, "mock").unwrap();
        let (handle, mut rx) = crate::db::DbWriterHandle::test_pair(8, 8);
        store.attach_db(handle);
        let s1 = store.clone();
        let id = p.id.clone();
        let paid = std::thread::spawn(move || s1.mark_paid(&id, None));
        let job1 = rx.critical.blocking_recv().expect("paid job");
        let crate::db::CriticalJob::Write { ack: ack1, .. } = job1 else { panic!("write job") };
        let s2 = store.clone();
        let id2 = p.id.clone();
        let failed = std::thread::spawn(move || s2.set_payment_status(&id2, "failed"));
        std::thread::sleep(std::time::Duration::from_millis(150));
        let job2 = rx.critical.try_recv().ok();
        let _ = ack1.send(Ok(()));
        paid.join().unwrap().unwrap().unwrap();
        let job2 = match job2 {
            Some(j) => j,
            None => rx.critical.blocking_recv().expect("failed job after paid ack"),
        };
        let crate::db::CriticalJob::Write { ack: ack2, .. } = job2 else { panic!("write job") };
        let _ = ack2.send(Ok(()));
        failed.join().unwrap().unwrap();
        assert_eq!(store.payment_by_id(&p.id).unwrap().status, "success");
    }

    #[test]
    fn json_save_failure_surfaces_and_leaves_memory_untouched() {
        let path = std::env::temp_dir().join("no-such-dir-b1b/billing.json");
        let s = BillingStore::load(path);
        let basic = plan_by_id("basic").unwrap();
        assert!(s.create_payment("u1", "a@b.c", &basic, "mock").is_err());
        assert!(s.payments_of("u1").is_empty());
    }

    #[test]
    fn usage_writes_are_keyed_per_user_and_coalesce() {
        let s = store();
        let (handle, mut rx) = crate::db::DbWriterHandle::test_pair(4, 4);
        s.attach_db(handle);
        s.add_usage("u1", &UsageTotals { llm_prompt_tokens: 10, ..Default::default() }).unwrap();
        s.add_usage("u1", &UsageTotals { llm_prompt_tokens: 5, ..Default::default() }).unwrap();
        let job = rx.bulk.blocking_recv().expect("one coalesced usage job");
        assert_eq!(job.key.as_deref(), Some("usage:u1"));
        assert!(rx.bulk.try_recv().is_err(), "second usage write coalesces into first");
        assert_eq!(s.usage_of("u1").total(), 15);
    }

    #[test]
    fn seed_from_env_persist_failure_surfaces_and_leaves_settings() {
        std::env::set_var("LEGAL_RAG_YOUPI_URL", "https://pay.example.test");
        std::env::set_var("LEGAL_RAG_PAYMENT_PROVIDER", "youpi");
        let store = std::sync::Arc::new(store());
        let (handle, mut rx) = crate::db::DbWriterHandle::test_pair(4, 4);
        store.attach_db(handle);
        let s2 = store.clone();
        let t = std::thread::spawn(move || s2.seed_from_env());
        let job = rx.critical.blocking_recv().expect("seed persist job");
        let crate::db::CriticalJob::Write { ack, .. } = job else { panic!("write job") };
        let _ = ack.send(Err("db exploded".to_string()));
        let result = t.join().unwrap();
        std::env::remove_var("LEGAL_RAG_YOUPI_URL");
        std::env::remove_var("LEGAL_RAG_PAYMENT_PROVIDER");
        assert!(result.is_err(), "seed persist failure must surface");
        assert_eq!(store.settings().provider, "mock", "failed ack leaves settings untouched");
    }
}
