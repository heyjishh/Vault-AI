//! Pure SQL builders for the Postgres system DB.
//!
//! Every function returns a [`DbWrite`] (or a batch of them) built from
//! the app's own structs — no DB access, no I/O, fully unit-testable.
//! All upserts are idempotent (`ON CONFLICT ... DO UPDATE`), so the
//! migration binary and the 5-minute snapshots can re-run safely.

use sha2::{Digest, Sha256};

use legal_rag_auth::UserSnapshot;
use legal_rag_rag::{
    citator::TreatmentKind, citator_v2::StoredV2Edge, citator_v2::StoredV2Kind, graph::Entity,
    graph::Relation, DocStatus, DocStatusRecord, DocumentInfo, ManifestEvent, TreatmentEdge,
};

use crate::activity::ActivityEvent;
use crate::agent_chat::{ChatMessage, ChatThread};
use crate::annotations::AnnotationRecord;
use crate::billing::{Payment, PaymentSettings, Subscription, UsagePeriod};
use crate::db::{DbParam, DbWrite};
use crate::edits::EditRecord;
use crate::golden::{GoldenRule, RunSummary};
use crate::cases::{CaseTask, Client, ClientInvoice, ClientPayment, FeeEntry, Hearing, Party};
use crate::matters::Matter;
use crate::prompts::Prompt;
use crate::runs::RunRecord;
use crate::settings::Settings;
use crate::spaces::Space;

/// Serialize an enum with serde (all the enums here are snake_case)
/// and take the resulting string — the single source of truth for
/// the text stored in `status`/`kind` columns.
fn enum_str<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|j| j.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn p_text(s: &str) -> DbParam {
    DbParam::text(s)
}
fn p_text_opt(s: &Option<String>) -> DbParam {
    DbParam::text_opt(s.clone())
}
fn p_time(t: chrono::DateTime<chrono::Utc>) -> DbParam {
    DbParam::time(t)
}
fn p_time_opt(t: Option<chrono::DateTime<chrono::Utc>>) -> DbParam {
    DbParam::time_opt(t)
}
fn p_json<T: serde::Serialize>(v: &T) -> DbParam {
    DbParam::json(v)
}
fn p_json_opt<T: serde::Serialize>(v: Option<&T>) -> DbParam {
    DbParam::json_opt(v)
}

// ---------------------------------------------------------------- users ---

pub fn upsert_user(u: &UserSnapshot) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO users (id, email, password_hash, created_at, role) VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (id) DO UPDATE SET email = EXCLUDED.email, password_hash = EXCLUDED.password_hash, \
         created_at = EXCLUDED.created_at, role = EXCLUDED.role",
        vec![
            p_text(&u.id),
            p_text(&u.email),
            p_text(&u.password_hash),
            p_time(u.created_at),
            p_text(&u.role),
        ],
    )
}

pub fn delete_user(id: &str) -> DbWrite {
    DbWrite::sql("DELETE FROM users WHERE id = $1", vec![p_text(id)])
}

// ----------------------------------------------------------- agent chats ---

fn insert_message_sql(thread_id: &str, idx: i32, m: &ChatMessage) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO chat_messages (thread_id, idx, role, text, created_at, run_id, tokens, stopped, \
         trace, citations, edit_ids, export_ids, doc_ids, thinking) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9::jsonb, $10::jsonb, $11::jsonb, $12::jsonb, $13::jsonb, $14::jsonb)",
        vec![
            p_text(thread_id),
            DbParam::int(idx as i64),
            p_text(&m.role),
            p_text(&m.text),
            p_time(m.created_at),
            p_text_opt(&m.run_id),
            DbParam::int_u64(m.tokens),
            p_text_opt(&m.stopped),
            p_json(&m.trace),
            p_json(&m.citations),
            p_json(&m.edit_ids),
            p_json(&m.export_ids),
            p_json(&m.doc_ids),
            p_json(&m.thinking),
        ],
    )
}

/// Upsert one thread row plus its messages (old messages for the
/// thread are replaced — one transaction, so a thread is never
/// half-written).
pub fn upsert_thread(t: &ChatThread) -> DbWrite {
    let mut writes = vec![DbWrite::sql(
        "INSERT INTO agent_chats (id, owner_email, matter_id, matter_ids, title, events, profile, created_at, updated_at) \
         VALUES ($1, $2, $3, $4::jsonb, $5, $6::jsonb, $7, $8, $9) \
         ON CONFLICT (id) DO UPDATE SET owner_email = EXCLUDED.owner_email, matter_id = EXCLUDED.matter_id, \
         matter_ids = EXCLUDED.matter_ids, title = EXCLUDED.title, events = EXCLUDED.events, \
         profile = EXCLUDED.profile, created_at = EXCLUDED.created_at, updated_at = EXCLUDED.updated_at",
        vec![
            p_text(&t.id),
            p_text(&t.owner_email),
            p_text_opt(&t.matter_id),
            p_json(&t.matter_ids),
            p_text(&t.title),
            p_json(&t.events),
            p_text(&t.profile),
            p_time(t.created_at),
            p_time(t.updated_at),
        ],
    )];
    writes.push(DbWrite::sql(
        "DELETE FROM chat_messages WHERE thread_id = $1",
        vec![p_text(&t.id)],
    ));
    for (i, m) in t.messages.iter().enumerate() {
        writes.push(insert_message_sql(&t.id, i as i32, m));
    }
    DbWrite::Batch(writes)
}

pub fn delete_thread(id: &str) -> DbWrite {
    // chat_messages cascade.
    DbWrite::sql("DELETE FROM agent_chats WHERE id = $1", vec![p_text(id)])
}

// ------------------------------------------------------------ agent runs ---

pub fn upsert_run(r: &RunRecord) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO agent_runs (id, owner_email, kind, name, input, status, steps, tokens, report, error, trace, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::jsonb, $12) \
         ON CONFLICT (id) DO UPDATE SET owner_email = EXCLUDED.owner_email, kind = EXCLUDED.kind, \
         name = EXCLUDED.name, input = EXCLUDED.input, status = EXCLUDED.status, steps = EXCLUDED.steps, \
         tokens = EXCLUDED.tokens, report = EXCLUDED.report, error = EXCLUDED.error, trace = EXCLUDED.trace, \
         created_at = EXCLUDED.created_at",
        vec![
            p_text(&r.id),
            p_text(&r.owner_email),
            p_text(&r.kind),
            p_text(&r.name),
            p_text(&r.input),
            p_text(&r.status),
            DbParam::int_usize(r.steps),
            DbParam::int_u64(r.tokens),
            p_text(&r.report),
            p_text_opt(&r.error),
            p_json(&r.trace),
            p_time(r.created_at),
        ],
    )
}

pub fn delete_runs(ids: &[String]) -> DbWrite {
    DbWrite::Batch(
        ids.iter()
            .map(|id| DbWrite::sql("DELETE FROM agent_runs WHERE id = $1", vec![p_text(id)]))
            .collect(),
    )
}

// --------------------------------------------------------------- activity ---

pub fn insert_event(e: &ActivityEvent) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO activity (id, user_id, user_email, kind, title, detail, matter_id, result_excerpt, payload, citations, tokens, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9::jsonb, $10, $11, $12) ON CONFLICT (id) DO NOTHING",
        vec![
            p_text(&e.id),
            p_text(&e.user_id),
            p_text(&e.user_email),
            p_text(&e.kind),
            p_text(&e.title),
            p_text(&e.detail),
            p_text_opt(&e.matter_id),
            p_text(&e.result_excerpt),
            p_json_opt(e.payload.as_ref()),
            DbParam::int_usize(e.citations),
            DbParam::int_u64(e.tokens),
            p_time(e.created_at),
        ],
    )
}

pub fn delete_events(ids: &[String]) -> DbWrite {
    DbWrite::Batch(
        ids.iter()
            .map(|id| DbWrite::sql("DELETE FROM activity WHERE id = $1", vec![p_text(id)]))
            .collect(),
    )
}

// ---------------------------------------------------------------- matters ---

pub fn upsert_matter(m: &Matter) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO matters (id, title, client, kind, status, notes, document_ids, is_default, space_id, created_by, created_at, updated_at, \
         case_number, cnr, court, bench, case_type, stage, filing_date, responsible_user_id, client_id, \
         cnr_court_level, status_source, status_checked_at, status_checked_by, last_order_date) \
         VALUES ($1, $2, $3, $4, $5, $6, $7::jsonb, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26) \
         ON CONFLICT (id) DO UPDATE SET title = EXCLUDED.title, client = EXCLUDED.client, kind = EXCLUDED.kind, \
         status = EXCLUDED.status, notes = EXCLUDED.notes, document_ids = EXCLUDED.document_ids, \
         is_default = EXCLUDED.is_default, space_id = EXCLUDED.space_id, created_by = EXCLUDED.created_by, \
         created_at = EXCLUDED.created_at, updated_at = EXCLUDED.updated_at, \
         case_number = EXCLUDED.case_number, cnr = EXCLUDED.cnr, court = EXCLUDED.court, bench = EXCLUDED.bench, \
         case_type = EXCLUDED.case_type, stage = EXCLUDED.stage, filing_date = EXCLUDED.filing_date, \
         responsible_user_id = EXCLUDED.responsible_user_id, client_id = EXCLUDED.client_id, \
         cnr_court_level = EXCLUDED.cnr_court_level, status_source = EXCLUDED.status_source, \
         status_checked_at = EXCLUDED.status_checked_at, status_checked_by = EXCLUDED.status_checked_by, \
         last_order_date = EXCLUDED.last_order_date",
        vec![
            p_text(&m.id),
            p_text(&m.title),
            p_text(&m.client),
            p_text(&m.kind),
            p_text(&m.status),
            p_text(&m.notes),
            p_json(&m.document_ids),
            DbParam::bool(m.is_default),
            p_text_opt(&m.space_id),
            p_text(&m.created_by),
            p_time(m.created_at),
            p_time(m.updated_at),
            p_text_opt(&m.case_number),
            p_text_opt(&m.cnr),
            p_text_opt(&m.court),
            p_text_opt(&m.bench),
            p_text_opt(&m.case_type),
            p_text_opt(&m.stage),
            p_time_opt(m.filing_date),
            p_text_opt(&m.responsible_user_id),
            p_text_opt(&m.client_id),
            p_text_opt(&m.cnr_court_level),
            p_text_opt(&m.status_source),
            p_time_opt(m.status_checked_at),
            p_text_opt(&m.status_checked_by),
            p_time_opt(m.last_order_date),
        ],
    )
}

pub fn delete_matter(id: &str) -> DbWrite {
    DbWrite::sql("DELETE FROM matters WHERE id = $1", vec![p_text(id)])
}

// ----------------------------------------------------------- case records ---

pub fn upsert_party(p: &Party) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO case_parties (id, matter_id, space_id, name, role, advocate, contact, created_by, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         ON CONFLICT (id) DO UPDATE SET matter_id = EXCLUDED.matter_id, space_id = EXCLUDED.space_id, \
         name = EXCLUDED.name, role = EXCLUDED.role, advocate = EXCLUDED.advocate, \
         contact = EXCLUDED.contact, created_by = EXCLUDED.created_by, \
         created_at = EXCLUDED.created_at, updated_at = EXCLUDED.updated_at",
        vec![
            p_text(&p.id),
            p_text(&p.matter_id),
            p_text(&p.space_id),
            p_text(&p.name),
            p_text(&p.role),
            p_text_opt(&p.advocate),
            p_text_opt(&p.contact),
            p_text(&p.created_by),
            p_time(p.created_at),
            p_time(p.updated_at),
        ],
    )
}

pub fn upsert_hearing(h: &Hearing) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO hearings (id, matter_id, space_id, hearing_at, court, bench, purpose, outcome, next_date, next_hearing_id, order_document_id, created_by, created_at, updated_at, source) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) \
         ON CONFLICT (id) DO UPDATE SET matter_id = EXCLUDED.matter_id, space_id = EXCLUDED.space_id, \
         hearing_at = EXCLUDED.hearing_at, court = EXCLUDED.court, bench = EXCLUDED.bench, \
         purpose = EXCLUDED.purpose, outcome = EXCLUDED.outcome, next_date = EXCLUDED.next_date, \
         next_hearing_id = EXCLUDED.next_hearing_id, \
         order_document_id = EXCLUDED.order_document_id, created_by = EXCLUDED.created_by, \
         created_at = EXCLUDED.created_at, updated_at = EXCLUDED.updated_at, source = EXCLUDED.source",
        vec![
            p_text(&h.id),
            p_text(&h.matter_id),
            p_text(&h.space_id),
            p_time(h.hearing_at),
            p_text_opt(&h.court),
            p_text_opt(&h.bench),
            p_text(&h.purpose),
            p_text_opt(&h.outcome),
            p_time_opt(h.next_date),
            p_text_opt(&h.next_hearing_id),
            p_text_opt(&h.order_document_id),
            p_text(&h.created_by),
            p_time(h.created_at),
            p_time(h.updated_at),
            p_text_opt(&h.source),
        ],
    )
}

pub fn upsert_case_task(t: &CaseTask) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO case_tasks (id, matter_id, space_id, title, due_at, assignee_user_id, status, priority, kind, completed_at, completion_note, created_by, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
         ON CONFLICT (id) DO UPDATE SET matter_id = EXCLUDED.matter_id, space_id = EXCLUDED.space_id, \
         title = EXCLUDED.title, due_at = EXCLUDED.due_at, assignee_user_id = EXCLUDED.assignee_user_id, \
         status = EXCLUDED.status, priority = EXCLUDED.priority, kind = EXCLUDED.kind, \
         completed_at = EXCLUDED.completed_at, completion_note = EXCLUDED.completion_note, \
         created_by = EXCLUDED.created_by, created_at = EXCLUDED.created_at, updated_at = EXCLUDED.updated_at",
        vec![
            p_text(&t.id),
            p_text(&t.matter_id),
            p_text(&t.space_id),
            p_text(&t.title),
            p_time_opt(t.due_at),
            p_text_opt(&t.assignee_user_id),
            p_text(&t.status),
            p_text(&t.priority),
            p_text(&t.kind),
            p_time_opt(t.completed_at),
            p_text_opt(&t.completion_note),
            p_text(&t.created_by),
            p_time(t.created_at),
            p_time(t.updated_at),
        ],
    )
}

pub fn upsert_client(c: &Client) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO clients (id, space_id, name, kind, email, phone, address, notes, created_by, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
         ON CONFLICT (id) DO UPDATE SET space_id = EXCLUDED.space_id, \
         name = EXCLUDED.name, kind = EXCLUDED.kind, email = EXCLUDED.email, \
         phone = EXCLUDED.phone, address = EXCLUDED.address, notes = EXCLUDED.notes, \
         created_by = EXCLUDED.created_by, \
         created_at = EXCLUDED.created_at, updated_at = EXCLUDED.updated_at",
        vec![
            p_text(&c.id),
            p_text(&c.space_id),
            p_text(&c.name),
            p_text(&c.kind),
            p_text_opt(&c.email),
            p_text_opt(&c.phone),
            p_text_opt(&c.address),
            p_text_opt(&c.notes),
            p_text(&c.created_by),
            p_time(c.created_at),
            p_time(c.updated_at),
        ],
    )
}

pub fn upsert_fee_entry(f: &FeeEntry) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO fee_entries (id, matter_id, space_id, kind, amount_paise, description, entry_date, billable, invoice_id, minutes, rate_paise_per_hour, created_by, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
         ON CONFLICT (id) DO UPDATE SET matter_id = EXCLUDED.matter_id, space_id = EXCLUDED.space_id, \
         kind = EXCLUDED.kind, amount_paise = EXCLUDED.amount_paise, \
         description = EXCLUDED.description, entry_date = EXCLUDED.entry_date, \
         billable = EXCLUDED.billable, invoice_id = EXCLUDED.invoice_id, \
         minutes = EXCLUDED.minutes, rate_paise_per_hour = EXCLUDED.rate_paise_per_hour, \
         created_by = EXCLUDED.created_by, \
         created_at = EXCLUDED.created_at, updated_at = EXCLUDED.updated_at",
        vec![
            p_text(&f.id),
            p_text(&f.matter_id),
            p_text(&f.space_id),
            p_text(&f.kind),
            DbParam::int(f.amount_paise),
            p_text(&f.description),
            p_time(f.entry_date),
            DbParam::bool(f.billable),
            p_text_opt(&f.invoice_id),
            DbParam::IntOpt(f.minutes),
            DbParam::IntOpt(f.rate_paise_per_hour),
            p_text(&f.created_by),
            p_time(f.created_at),
            p_time(f.updated_at),
        ],
    )
}

pub fn upsert_client_invoice(i: &ClientInvoice) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO client_invoices (id, space_id, client_id, matter_id, number, amount_paise, tax_bps, tax_paise, status, issued_on, due_on, pdf_document_id, created_by, created_at, updated_at, snapshot_client_name, snapshot_matter_title, snapshot_lines) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18::jsonb) \
         ON CONFLICT (id) DO UPDATE SET space_id = EXCLUDED.space_id, \
         client_id = EXCLUDED.client_id, matter_id = EXCLUDED.matter_id, \
         number = EXCLUDED.number, amount_paise = EXCLUDED.amount_paise, \
         tax_bps = EXCLUDED.tax_bps, tax_paise = EXCLUDED.tax_paise, \
         status = EXCLUDED.status, issued_on = EXCLUDED.issued_on, \
         due_on = EXCLUDED.due_on, pdf_document_id = EXCLUDED.pdf_document_id, \
         created_by = EXCLUDED.created_by, \
         created_at = EXCLUDED.created_at, updated_at = EXCLUDED.updated_at, \
         snapshot_client_name = EXCLUDED.snapshot_client_name, \
         snapshot_matter_title = EXCLUDED.snapshot_matter_title, \
         snapshot_lines = EXCLUDED.snapshot_lines",
        vec![
            p_text(&i.id),
            p_text(&i.space_id),
            p_text(&i.client_id),
            p_text_opt(&i.matter_id),
            p_text(&i.number),
            DbParam::int(i.amount_paise),
            DbParam::int(i.tax_bps),
            DbParam::int(i.tax_paise),
            p_text(&i.status),
            p_time_opt(i.issued_on),
            p_time_opt(i.due_on),
            p_text_opt(&i.pdf_document_id),
            p_text(&i.created_by),
            p_time(i.created_at),
            p_time(i.updated_at),
            p_text_opt(&i.snapshot_client_name),
            p_text_opt(&i.snapshot_matter_title),
            p_json(&i.snapshot_lines),
        ],
    )
}

pub fn delete_client_invoice(id: &str) -> DbWrite {
    DbWrite::sql("DELETE FROM client_invoices WHERE id = $1", vec![p_text(id)])
}

pub fn upsert_client_payment(p: &ClientPayment) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO client_payments (id, space_id, invoice_id, amount_paise, paid_on, method, reference, created_by, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
         ON CONFLICT (id) DO UPDATE SET space_id = EXCLUDED.space_id, \
         invoice_id = EXCLUDED.invoice_id, amount_paise = EXCLUDED.amount_paise, \
         paid_on = EXCLUDED.paid_on, method = EXCLUDED.method, \
         reference = EXCLUDED.reference, created_by = EXCLUDED.created_by, \
         created_at = EXCLUDED.created_at, updated_at = EXCLUDED.updated_at",
        vec![
            p_text(&p.id),
            p_text(&p.space_id),
            p_text(&p.invoice_id),
            DbParam::int(p.amount_paise),
            p_time(p.paid_on),
            p_text(&p.method),
            p_text_opt(&p.reference),
            p_text(&p.created_by),
            p_time(p.created_at),
            p_time(p.updated_at),
        ],
    )
}

pub fn delete_client_payment(id: &str) -> DbWrite {
    DbWrite::sql("DELETE FROM client_payments WHERE id = $1", vec![p_text(id)])
}

pub fn delete_fee_entry(id: &str) -> DbWrite {
    DbWrite::sql("DELETE FROM fee_entries WHERE id = $1", vec![p_text(id)])
}

pub fn delete_client(id: &str) -> DbWrite {
    DbWrite::sql("DELETE FROM clients WHERE id = $1", vec![p_text(id)])
}

pub fn delete_party(id: &str) -> DbWrite {
    DbWrite::sql("DELETE FROM case_parties WHERE id = $1", vec![p_text(id)])
}

pub fn delete_hearing(id: &str) -> DbWrite {
    DbWrite::sql("DELETE FROM hearings WHERE id = $1", vec![p_text(id)])
}

pub fn delete_case_task(id: &str) -> DbWrite {
    DbWrite::sql("DELETE FROM case_tasks WHERE id = $1", vec![p_text(id)])
}

/// Matter deletion cascade: the child tables, one acked batch.
pub fn delete_case_records_for_matter(matter_id: &str) -> DbWrite {
    DbWrite::Batch(vec![
        DbWrite::sql("DELETE FROM case_tasks WHERE matter_id = $1", vec![p_text(matter_id)]),
        DbWrite::sql("DELETE FROM hearings WHERE matter_id = $1", vec![p_text(matter_id)]),
        DbWrite::sql("DELETE FROM case_parties WHERE matter_id = $1", vec![p_text(matter_id)]),
        DbWrite::sql("DELETE FROM fee_entries WHERE matter_id = $1", vec![p_text(matter_id)]),
    ])
}

// -------------------------------------------------------------- documents ---

const DOCUMENT_SPEC: RowSpec = RowSpec {
    table: "documents",
    columns: "id, title, source_uri, chars, chunks, chunk_ids, ingested_at, meta, uploaded_by",
    casts: &["", "", "", "", "", "::jsonb", "", "::jsonb", ""],
    conflict: "(id) DO UPDATE SET title = EXCLUDED.title, source_uri = EXCLUDED.source_uri, chars = EXCLUDED.chars, chunks = EXCLUDED.chunks, chunk_ids = EXCLUDED.chunk_ids, ingested_at = EXCLUDED.ingested_at, meta = EXCLUDED.meta, uploaded_by = EXCLUDED.uploaded_by",
};

fn document_params(d: &DocumentInfo) -> Vec<DbParam> {
    vec![
        p_text(&d.id),
        p_text(&d.title),
        p_text(&d.source_uri),
        DbParam::int_usize(d.chars),
        DbParam::int_usize(d.chunks),
        p_json(&d.chunk_ids),
        p_time(d.ingested_at),
        p_json(&d.meta),
        p_text_opt(&d.uploaded_by),
    ]
}

pub fn upsert_document(d: &DocumentInfo) -> DbWrite {
    one_row(&DOCUMENT_SPEC, d, |d| d.id.clone(), document_params)
}

pub fn doc_status_str(status: DocStatus) -> &'static str {
    match status {
        DocStatus::Pending => "pending",
        DocStatus::Processing => "processing",
        DocStatus::Ready => "ready",
        DocStatus::Failed => "failed",
    }
}

const DOC_STATUS_SPEC: RowSpec = RowSpec {
    table: "document_status",
    columns: "doc_id, file_name, status, error, chunks, modal_items, updated_at",
    casts: &["", "", "", "", "", "", ""],
    conflict: "(doc_id) DO UPDATE SET file_name = EXCLUDED.file_name, status = EXCLUDED.status, error = EXCLUDED.error, chunks = EXCLUDED.chunks, modal_items = EXCLUDED.modal_items, updated_at = EXCLUDED.updated_at",
};

fn doc_status_params(r: &DocStatusRecord) -> Vec<DbParam> {
    vec![
        p_text(&r.doc_id),
        p_text(&r.file_name),
        p_text(doc_status_str(r.status)),
        p_text_opt(&r.error),
        DbParam::int_usize(r.chunks),
        DbParam::int_usize(r.modal_items),
        p_time(r.updated_at),
    ]
}

pub fn upsert_doc_status(r: &DocStatusRecord) -> DbWrite {
    one_row(&DOC_STATUS_SPEC, r, |r| r.doc_id.clone(), doc_status_params)
}

pub fn delete_document(id: &str) -> DbWrite {
    // document_status cascades.
    DbWrite::sql("DELETE FROM documents WHERE id = $1", vec![p_text(id)])
}

// --------------------------------------------------------------- settings ---

pub fn upsert_settings(s: &Settings) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO settings (key, value) VALUES ('settings', $1::jsonb) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        vec![p_json(s)],
    )
}

// ---------------------------------------------------------------- prompts ---

pub fn upsert_prompt(p: &Prompt) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO prompts (id, title, body, category, owner_email, shared, suggested, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
         ON CONFLICT (id) DO UPDATE SET title = EXCLUDED.title, body = EXCLUDED.body, category = EXCLUDED.category, \
         owner_email = EXCLUDED.owner_email, shared = EXCLUDED.shared, suggested = EXCLUDED.suggested, \
         created_at = EXCLUDED.created_at, updated_at = EXCLUDED.updated_at",
        vec![
            p_text(&p.id),
            p_text(&p.title),
            p_text(&p.body),
            p_text(&p.category),
            p_text_opt(&p.owner_email),
            DbParam::bool(p.shared),
            DbParam::bool(p.suggested),
            p_time(p.created_at),
            p_time(p.updated_at),
        ],
    )
}

pub fn delete_prompt(id: &str) -> DbWrite {
    DbWrite::Batch(vec![
        DbWrite::sql("DELETE FROM prompts WHERE id = $1", vec![p_text(id)]),
        DbWrite::sql(
            "DELETE FROM prompt_stars WHERE prompt_id = $1",
            vec![p_text(id)],
        ),
    ])
}

pub fn insert_star(user_email: &str, prompt_id: &str) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO prompt_stars (user_email, prompt_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        vec![p_text(user_email), p_text(prompt_id)],
    )
}

pub fn delete_star(user_email: &str, prompt_id: &str) -> DbWrite {
    DbWrite::sql(
        "DELETE FROM prompt_stars WHERE user_email = $1 AND prompt_id = $2",
        vec![p_text(user_email), p_text(prompt_id)],
    )
}

// ----------------------------------------------------------------- spaces ---

pub fn upsert_space(s: &Space) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO spaces (id, name, owner_id, members, created_at, updated_at) \
         VALUES ($1, $2, $3, $4::jsonb, $5, $6) \
         ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name, owner_id = EXCLUDED.owner_id, \
         members = EXCLUDED.members, created_at = EXCLUDED.created_at, updated_at = EXCLUDED.updated_at",
        vec![
            p_text(&s.id),
            p_text(&s.name),
            p_text(&s.owner_id),
            p_json(&s.members),
            p_time(s.created_at),
            p_time(s.updated_at),
        ],
    )
}

pub fn delete_space(id: &str) -> DbWrite {
    DbWrite::sql("DELETE FROM spaces WHERE id = $1", vec![p_text(id)])
}

// ------------------------------------------------------------ annotations ---

pub fn upsert_annotation(a: &AnnotationRecord) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO annotations (id, question, answer, citations, qvec, scope_doc_ids, corpus_fp, source, created_by, created_at, enabled) \
         VALUES ($1, $2, $3, $4::jsonb, $5::jsonb, $6::jsonb, $7, $8, $9, $10, $11) \
         ON CONFLICT (id) DO UPDATE SET question = EXCLUDED.question, answer = EXCLUDED.answer, \
         citations = EXCLUDED.citations, qvec = EXCLUDED.qvec, scope_doc_ids = EXCLUDED.scope_doc_ids, \
         corpus_fp = EXCLUDED.corpus_fp, source = EXCLUDED.source, created_by = EXCLUDED.created_by, \
         created_at = EXCLUDED.created_at, enabled = EXCLUDED.enabled",
        vec![
            p_text(&a.id),
            p_text(&a.question),
            p_text(&a.answer),
            p_json(&a.citations),
            p_json(&a.qvec),
            p_json_opt(a.scope_doc_ids.as_ref()),
            p_text(&a.corpus_fp),
            p_text(&a.source),
            p_text(&a.created_by),
            p_time(a.created_at),
            DbParam::bool(a.enabled),
        ],
    )
}

pub fn delete_annotation(id: &str) -> DbWrite {
    DbWrite::sql("DELETE FROM annotations WHERE id = $1", vec![p_text(id)])
}

// ---------------------------------------------------------------- billing ---

pub fn upsert_subscription(s: &Subscription) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO billing_subscriptions (user_id, plan_id, status, period_start, period_end, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (user_id) DO UPDATE SET plan_id = EXCLUDED.plan_id, status = EXCLUDED.status, \
         period_start = EXCLUDED.period_start, period_end = EXCLUDED.period_end, updated_at = EXCLUDED.updated_at",
        vec![
            p_text(&s.user_id),
            p_text(&s.plan_id),
            p_text(&s.status),
            p_time(s.period_start),
            p_time(s.period_end),
            p_time(s.updated_at),
        ],
    )
}

pub fn upsert_usage(user_id: &str, u: &UsagePeriod) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO billing_usage (user_id, period_start, llm_prompt_tokens, llm_completion_tokens, embedding_tokens) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (user_id) DO UPDATE SET period_start = EXCLUDED.period_start, \
         llm_prompt_tokens = EXCLUDED.llm_prompt_tokens, llm_completion_tokens = EXCLUDED.llm_completion_tokens, \
         embedding_tokens = EXCLUDED.embedding_tokens",
        vec![
            p_text(user_id),
            p_time(u.period_start),
            DbParam::int_u64(u.llm_prompt_tokens),
            DbParam::int_u64(u.llm_completion_tokens),
            DbParam::int_u64(u.embedding_tokens),
        ],
    )
}

/// Usage delta SQL (C5): adds the delta to stored totals for the
/// same period, resets to the delta when the stored period is
/// older, and ignores a stale delta queued before a newer period
/// began (payment reset) via the WHERE clause. Period alignment
/// slack is 1s, matching the store's period check.
pub(crate) fn usage_delta_sql() -> &'static str {
    "INSERT INTO billing_usage (user_id, period_start, llm_prompt_tokens, llm_completion_tokens, embedding_tokens) \
     VALUES ($1, $2, $3, $4, $5) \
     ON CONFLICT (user_id) DO UPDATE SET \
     period_start = EXCLUDED.period_start, \
     llm_prompt_tokens = CASE WHEN billing_usage.period_start < EXCLUDED.period_start - interval '1 second' \
       THEN EXCLUDED.llm_prompt_tokens \
       ELSE billing_usage.llm_prompt_tokens + EXCLUDED.llm_prompt_tokens END, \
     llm_completion_tokens = CASE WHEN billing_usage.period_start < EXCLUDED.period_start - interval '1 second' \
       THEN EXCLUDED.llm_completion_tokens \
       ELSE billing_usage.llm_completion_tokens + EXCLUDED.llm_completion_tokens END, \
     embedding_tokens = CASE WHEN billing_usage.period_start < EXCLUDED.period_start - interval '1 second' \
       THEN EXCLUDED.embedding_tokens \
       ELSE billing_usage.embedding_tokens + EXCLUDED.embedding_tokens END \
     WHERE billing_usage.period_start <= EXCLUDED.period_start + interval '1 second'"
}

/// One usage increment as a mergeable delta write (see
/// `DbWrite::UsageDelta`); `delta` carries only this operation's
/// tokens, not the running total.
pub fn add_usage_delta(user_id: &str, delta: &UsagePeriod) -> DbWrite {
    DbWrite::UsageDelta {
        user_id: user_id.to_string(),
        period_start: delta.period_start,
        llm_prompt_tokens: delta.llm_prompt_tokens,
        llm_completion_tokens: delta.llm_completion_tokens,
        embedding_tokens: delta.embedding_tokens,
    }
}

pub fn upsert_payment(p: &Payment) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO billing_payments (id, order_id, user_id, user_email, plan_id, amount_inr, provider, provider_payment_id, checkout_url, status, utr, created_at, completed_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) \
         ON CONFLICT (id) DO UPDATE SET order_id = EXCLUDED.order_id, user_id = EXCLUDED.user_id, \
         user_email = EXCLUDED.user_email, plan_id = EXCLUDED.plan_id, amount_inr = EXCLUDED.amount_inr, \
         provider = EXCLUDED.provider, provider_payment_id = EXCLUDED.provider_payment_id, \
         checkout_url = EXCLUDED.checkout_url, status = EXCLUDED.status, utr = EXCLUDED.utr, \
         created_at = EXCLUDED.created_at, completed_at = EXCLUDED.completed_at",
        vec![
            p_text(&p.id),
            p_text(&p.order_id),
            p_text(&p.user_id),
            p_text(&p.user_email),
            p_text(&p.plan_id),
            DbParam::int_u64(p.amount_inr),
            p_text(&p.provider),
            p_text_opt(&p.provider_payment_id),
            p_text_opt(&p.checkout_url),
            p_text(&p.status),
            p_text_opt(&p.utr),
            p_time(p.created_at),
            p_time_opt(p.completed_at),
        ],
    )
}

pub fn upsert_billing_settings(s: &PaymentSettings) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO billing_settings (key, value) VALUES ('settings', $1::jsonb) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        vec![p_json(s)],
    )
}

// ------------------------------------------------------------------ edits ---

pub fn upsert_edit(e: &EditRecord) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO document_edits (id, owner_email, owner_id, source, kind, matter_id, chunk_count, format, doc_id, root_doc_id, doc_title, instruction, status, edited_text, text_hash, diff, run_id, created_at, decided_at, approver, result_doc_id, version, receipt) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16::jsonb, $17, $18, $19, $20, $21, $22, $23) \
         ON CONFLICT (id) DO UPDATE SET owner_email = EXCLUDED.owner_email, owner_id = EXCLUDED.owner_id, \
         source = EXCLUDED.source, kind = EXCLUDED.kind, matter_id = EXCLUDED.matter_id, \
         chunk_count = EXCLUDED.chunk_count, format = EXCLUDED.format, doc_id = EXCLUDED.doc_id, \
         root_doc_id = EXCLUDED.root_doc_id, doc_title = EXCLUDED.doc_title, instruction = EXCLUDED.instruction, \
         status = EXCLUDED.status, edited_text = EXCLUDED.edited_text, text_hash = EXCLUDED.text_hash, \
         diff = EXCLUDED.diff, run_id = EXCLUDED.run_id, created_at = EXCLUDED.created_at, \
         decided_at = EXCLUDED.decided_at, approver = EXCLUDED.approver, result_doc_id = EXCLUDED.result_doc_id, \
         version = EXCLUDED.version, receipt = EXCLUDED.receipt",
        vec![
            p_text(&e.id),
            p_text(&e.owner_email),
            p_text(&e.owner_id),
            p_text(&e.source),
            p_text(&e.kind),
            p_text_opt(&e.matter_id),
            DbParam::int_usize(e.chunk_count),
            p_text_opt(&e.format),
            p_text(&e.doc_id),
            p_text(&e.root_doc_id),
            p_text(&e.doc_title),
            p_text(&e.instruction),
            p_text(&e.status),
            p_text(&e.edited_text),
            p_text(&e.text_hash),
            p_json(&e.diff),
            p_text_opt(&e.run_id),
            p_time(e.created_at),
            p_time_opt(e.decided_at),
            p_text_opt(&e.approver),
            p_text_opt(&e.result_doc_id),
            DbParam::IntOpt(e.version.map(|v| v as i64)),
            p_text_opt(&e.receipt),
        ],
    )
}

pub fn delete_edit(id: &str) -> DbWrite {
    DbWrite::sql("DELETE FROM document_edits WHERE id = $1", vec![p_text(id)])
}

// ----------------------------------------------------------------- golden ---

pub fn upsert_rule(r: &GoldenRule) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO golden_rules (id, question, expected_terms, expected_sources, notes, source, created_at, last_result) \
         VALUES ($1, $2, $3::jsonb, $4::jsonb, $5, $6, $7, $8::jsonb) \
         ON CONFLICT (id) DO UPDATE SET question = EXCLUDED.question, expected_terms = EXCLUDED.expected_terms, \
         expected_sources = EXCLUDED.expected_sources, notes = EXCLUDED.notes, source = EXCLUDED.source, \
         created_at = EXCLUDED.created_at, last_result = EXCLUDED.last_result",
        vec![
            p_text(&r.id),
            p_text(&r.question),
            p_json(&r.expected_terms),
            p_json(&r.expected_sources),
            p_text(&r.notes),
            p_text(&r.source),
            p_time(r.created_at),
            p_json_opt(r.last_result.as_ref()),
        ],
    )
}

pub fn delete_rule(id: &str) -> DbWrite {
    DbWrite::sql("DELETE FROM golden_rules WHERE id = $1", vec![p_text(id)])
}

pub fn upsert_last_run(s: &RunSummary) -> DbWrite {
    DbWrite::sql(
        "INSERT INTO golden_meta (key, value) VALUES ('last_run', $1::jsonb) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        vec![p_json(s)],
    )
}

// ------------------------------------------------------- multi-row upserts ---
//
// Snapshot replaces (I8) insert in multi-row statements of 500
// rows instead of one statement per row: a 36k-document snapshot
// is ~72 statements, so the single writer connection is not held
// for tens of thousands of round trips while critical acks queue
// behind it. Rows are deduped by conflict key (last wins) —
// Postgres rejects a multi-row ON CONFLICT DO UPDATE that would
// affect the same row twice, which per-row upserts tolerated.

struct RowSpec {
    table: &'static str,
    columns: &'static str,
    /// Per-column cast suffix (e.g. "::jsonb"), "" for none.
    casts: &'static [&'static str],
    conflict: &'static str,
}

fn multi_row_upserts<T>(
    spec: &RowSpec,
    rows: &[T],
    key: impl Fn(&T) -> String,
    params: impl Fn(&T) -> Vec<DbParam>,
) -> Vec<DbWrite> {
    let mut order: Vec<&T> = Vec::with_capacity(rows.len());
    let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for row in rows {
        match index.get(&key(row)) {
            Some(&i) => order[i] = row,
            None => {
                index.insert(key(row), order.len());
                order.push(row);
            }
        }
    }
    let width = spec.casts.len();
    order
        .chunks(500)
        .map(|chunk| {
            let mut sql = format!("INSERT INTO {} ({}) VALUES ", spec.table, spec.columns);
            let mut all_params: Vec<DbParam> = Vec::with_capacity(chunk.len() * width);
            for (i, row) in chunk.iter().enumerate() {
                if i > 0 {
                    sql.push_str(", ");
                }
                sql.push('(');
                for (j, cast) in spec.casts.iter().enumerate() {
                    if j > 0 {
                        sql.push_str(", ");
                    }
                    sql.push_str(&format!("${}{}", i * width + j + 1, cast));
                }
                sql.push(')');
                all_params.extend(params(row));
            }
            sql.push_str(&format!(" ON CONFLICT {}", spec.conflict));
            DbWrite::sql(sql, all_params)
        })
        .collect()
}

fn one_row<T>(
    spec: &RowSpec,
    row: &T,
    key: impl Fn(&T) -> String,
    params: impl Fn(&T) -> Vec<DbParam>,
) -> DbWrite {
    multi_row_upserts(spec, std::slice::from_ref(row), key, params)
        .into_iter()
        .next()
        .expect("one row always yields one statement")
}

// ------------------------------------------------------------------ graph ---

const ENTITY_SPEC: RowSpec = RowSpec {
    table: "graph_entities",
    columns: "name, kind, description, chunk_ids",
    casts: &["", "", "", "::jsonb"],
    conflict: "(name) DO UPDATE SET kind = EXCLUDED.kind, description = EXCLUDED.description, chunk_ids = EXCLUDED.chunk_ids",
};

fn entity_params(e: &Entity) -> Vec<DbParam> {
    vec![p_text(&e.name), p_text(&e.kind), p_text(&e.description), p_json(&e.chunk_ids)]
}

pub fn upsert_entity(e: &Entity) -> DbWrite {
    one_row(&ENTITY_SPEC, e, |e| e.name.clone(), entity_params)
}

/// Surrogate id for a relation: hex sha256 of "from|to|description".
/// Deterministic, so identical relations dedupe and distinct ones
/// (same pair, different description) coexist.
pub fn relation_id(from: &str, to: &str, description: &str) -> String {
    let mut h = Sha256::new();
    h.update(from.as_bytes());
    h.update(b"|");
    h.update(to.as_bytes());
    h.update(b"|");
    h.update(description.as_bytes());
    hex_encode(&h.finalize())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

const RELATION_SPEC: RowSpec = RowSpec {
    table: "graph_relations",
    columns: "id, from_name, to_name, description, chunk_ids",
    casts: &["", "", "", "", "::jsonb"],
    conflict: "(id) DO UPDATE SET from_name = EXCLUDED.from_name, to_name = EXCLUDED.to_name, description = EXCLUDED.description, chunk_ids = EXCLUDED.chunk_ids",
};

fn relation_params(r: &Relation) -> Vec<DbParam> {
    vec![
        p_text(&relation_id(&r.from, &r.to, &r.description)),
        p_text(&r.from),
        p_text(&r.to),
        p_text(&r.description),
        p_json(&r.chunk_ids),
    ]
}

pub fn upsert_relation(r: &Relation) -> DbWrite {
    one_row(&RELATION_SPEC, r, |r| relation_id(&r.from, &r.to, &r.description), relation_params)
}

// --------------------------------------------------------------- citators ---

const CITATOR_SPEC: RowSpec = RowSpec {
    table: "citator_edges",
    columns: "target, kind, source_doc_id, source_chunk_id, source_title, passage",
    casts: &["", "", "", "", "", ""],
    conflict: "(target, kind, source_doc_id, source_chunk_id) DO UPDATE SET source_title = EXCLUDED.source_title, passage = EXCLUDED.passage",
};

fn citator_params(e: &TreatmentEdge) -> Vec<DbParam> {
    vec![
        p_text(&e.target),
        p_text(&enum_str(&e.kind)),
        p_text(&e.source_doc_id),
        p_text(&e.source_chunk_id),
        p_text_opt(&e.source_title),
        p_text(&e.passage),
    ]
}

fn citator_key(e: &TreatmentEdge) -> String {
    format!("{}\u{1}{}\u{1}{}\u{1}{}", e.target, enum_str(&e.kind), e.source_doc_id, e.source_chunk_id)
}

pub fn upsert_citator_edge(e: &TreatmentEdge) -> DbWrite {
    one_row(&CITATOR_SPEC, e, citator_key, citator_params)
}

const CITATOR_V2_SPEC: RowSpec = RowSpec {
    table: "citator_v2_edges",
    columns: "target_name, target_doc_id, kind, source_doc_id, source_chunk_id, source_title, passage, linkage",
    casts: &["", "", "", "", "", "", "", ""],
    conflict: "(target_name, kind, source_doc_id, source_chunk_id) DO UPDATE SET target_doc_id = EXCLUDED.target_doc_id, source_title = EXCLUDED.source_title, passage = EXCLUDED.passage, linkage = EXCLUDED.linkage",
};

fn citator_v2_params(e: &StoredV2Edge) -> Vec<DbParam> {
    vec![
        p_text(&e.target_name),
        p_text_opt(&e.target_doc_id),
        p_text(&enum_str(&e.kind)),
        p_text(&e.source_doc_id),
        p_text(&e.source_chunk_id),
        p_text_opt(&e.source_title),
        p_text(&e.passage),
        p_text_opt(&e.linkage),
    ]
}

fn citator_v2_key(e: &StoredV2Edge) -> String {
    format!("{}\u{1}{}\u{1}{}\u{1}{}", e.target_name, enum_str(&e.kind), e.source_doc_id, e.source_chunk_id)
}

pub fn upsert_citator_v2_edge(e: &StoredV2Edge) -> DbWrite {
    one_row(&CITATOR_V2_SPEC, e, citator_v2_key, citator_v2_params)
}

pub fn kind_str(k: TreatmentKind) -> String {
    enum_str(&k)
}

pub fn v2_kind_str(k: StoredV2Kind) -> String {
    enum_str(&k)
}

// ------------------------------------------------- whole-table snapshots ---
//
// The 5-minute snapshot replaces a table atomically: DELETE + INSERTs
// in one transaction, on the bulk lane, coalesced per key, and
// generation-guarded (see db::DbWrite::Snapshot) so a stale process
// cannot overwrite a newer one's rows. Used only for the rag-internal
// stores (graph, documents, citators), whose mutations happen deep
// inside the pipeline rather than at a store seam — every store with
// a mutation seam writes targeted single rows instead.

pub fn snapshot_graph(
    entities: &[Entity],
    relations: &[Relation],
    generation: i64,
) -> DbWrite {
    let mut writes = vec![
        DbWrite::sql("DELETE FROM graph_relations", vec![]),
        DbWrite::sql("DELETE FROM graph_entities", vec![]),
    ];
    writes.extend(multi_row_upserts(&ENTITY_SPEC, entities, |e| e.name.clone(), entity_params));
    writes.extend(multi_row_upserts(
        &RELATION_SPEC,
        relations,
        |r| relation_id(&r.from, &r.to, &r.description),
        relation_params,
    ));
    DbWrite::Snapshot {
        key: "graph".to_string(),
        generation,
        writes,
    }
}

pub fn snapshot_documents(
    documents: &std::collections::HashMap<String, DocumentInfo>,
    status: &std::collections::HashMap<String, DocStatusRecord>,
    generation: i64,
) -> DbWrite {
    let mut writes = vec![
        DbWrite::sql("DELETE FROM document_status", vec![]),
        DbWrite::sql("DELETE FROM documents", vec![]),
    ];
    let mut docs: Vec<DocumentInfo> = documents.values().cloned().collect();
    docs.sort_by(|a, b| a.id.cmp(&b.id));
    writes.extend(multi_row_upserts(&DOCUMENT_SPEC, &docs, |d| d.id.clone(), document_params));
    let mut recs: Vec<DocStatusRecord> = status.values().cloned().collect();
    recs.sort_by(|a, b| a.doc_id.cmp(&b.doc_id));
    writes.extend(multi_row_upserts(&DOC_STATUS_SPEC, &recs, |r| r.doc_id.clone(), doc_status_params));
    DbWrite::Snapshot {
        key: "documents".to_string(),
        generation,
        writes,
    }
}

pub fn snapshot_citator(edges: &[TreatmentEdge], generation: i64) -> DbWrite {
    let mut writes = vec![DbWrite::sql("DELETE FROM citator_edges", vec![])];
    writes.extend(multi_row_upserts(&CITATOR_SPEC, edges, citator_key, citator_params));
    DbWrite::Snapshot {
        key: "citator".to_string(),
        generation,
        writes,
    }
}

pub fn snapshot_citator_v2(edges: &[StoredV2Edge], generation: i64) -> DbWrite {
    let mut writes = vec![DbWrite::sql("DELETE FROM citator_v2_edges", vec![])];
    writes.extend(multi_row_upserts(&CITATOR_V2_SPEC, edges, citator_v2_key, citator_v2_params));
    DbWrite::Snapshot {
        key: "citator_v2".to_string(),
        generation,
        writes,
    }
}

// ------------------------------------------------------- chunk manifest ---
//
// The done-docs resume record. Every builder is an idempotent upsert
// (`ON CONFLICT ... DO UPDATE`), so a re-ingest restarts a chunk's
// lifecycle cleanly and a retried event is harmless. Timestamps come
// from the database clock (`now()`). These writes are BEST-EFFORT:
// the server's manifest hook only enqueues them on the writer, and
// the pipeline never waits for them — a missing table or a failed
// write is logged + counted by the writer, never raised to chunking.

/// One manifest row upsert for any lifecycle event. `model` is the
/// embedding model id (filled by the server hook, not the pipeline).
pub fn manifest_write(event: &ManifestEvent, model: &str) -> DbWrite {
    // Cascading delete: a deleted document's manifest rows go with
    // it, so the resume record never claims orphaned chunks are
    // already ingested.
    if let ManifestEvent::Deleted { doc_id } = event {
        return DbWrite::sql(
            "DELETE FROM chunk_manifest WHERE doc_id = $1",
            vec![p_text(doc_id)],
        );
    }
    let error = match event {
        ManifestEvent::Failed { error, .. } => Some(error.clone()),
        _ => None,
    };
    // pending (re)starts the clock; processing keeps the pending
    // start; done/failed close the row out.
    let sql = match event {
        ManifestEvent::Pending { .. } => {
            "INSERT INTO chunk_manifest (doc_id, chunk_index, status, started_at, finished_at, error, model) \
             VALUES ($1, $2, 'pending', now(), NULL, NULL, $3) \
             ON CONFLICT (doc_id, chunk_index) DO UPDATE SET status = 'pending', started_at = now(), \
             finished_at = NULL, error = NULL, model = EXCLUDED.model"
        }
        ManifestEvent::Processing { .. } => {
            "INSERT INTO chunk_manifest (doc_id, chunk_index, status, started_at, finished_at, error, model) \
             VALUES ($1, $2, 'processing', now(), NULL, NULL, $3) \
             ON CONFLICT (doc_id, chunk_index) DO UPDATE SET status = 'processing', \
             started_at = COALESCE(chunk_manifest.started_at, now()), model = EXCLUDED.model"
        }
        ManifestEvent::Done { .. } => {
            "INSERT INTO chunk_manifest (doc_id, chunk_index, status, started_at, finished_at, error, model) \
             VALUES ($1, $2, 'done', now(), now(), NULL, $3) \
             ON CONFLICT (doc_id, chunk_index) DO UPDATE SET status = 'done', finished_at = now(), \
             error = NULL, model = EXCLUDED.model"
        }
        ManifestEvent::Failed { .. } => {
            "INSERT INTO chunk_manifest (doc_id, chunk_index, status, started_at, finished_at, error, model) \
             VALUES ($1, $2, 'failed', now(), now(), $4, $3) \
             ON CONFLICT (doc_id, chunk_index) DO UPDATE SET status = 'failed', finished_at = now(), \
             error = EXCLUDED.error, model = EXCLUDED.model"
        }
        ManifestEvent::Deleted { .. } => unreachable!("deleted events return early above"),
    };
    let mut params = vec![
        p_text(event.doc_id()),
        DbParam::int(event.chunk_index() as i64),
        p_text(model),
    ];
    if let Some(e) = error {
        params.push(p_text(&e));
    }
    DbWrite::sql(sql, params)
}


/// Coalescing manifest batcher: the pipeline emits pending ->
/// processing -> done per chunk (3 events/chunk); this keeps only
/// the latest status per (doc, chunk) and drains as ONE multi-row
/// upsert per document, so a 1,000-chunk document costs a handful
/// of bulk writes instead of 3,000 queue slots competing with
/// payments. Best-effort like the manifest itself: never blocks
/// chunking, drops are counted on the bulk lane.
pub struct ManifestBatcher {
    model: String,
    pending: std::collections::HashMap<(String, i32), ManifestEvent>,
    deleted: Vec<String>,
}

impl ManifestBatcher {
    pub fn new(model: &str) -> Self {
        Self {
            model: model.to_string(),
            pending: std::collections::HashMap::new(),
            deleted: Vec::new(),
        }
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len() + self.deleted.len()
    }

    /// Record one event; returns true when the caller should drain
    /// now (batch full, or a delete that must not wait behind
    /// re-ingest of the same doc).
    pub fn push(&mut self, event: ManifestEvent) -> bool {
        match event {
            ManifestEvent::Deleted { doc_id } => {
                self.pending.retain(|(d, _), _| d != &doc_id);
                self.deleted.push(doc_id);
                true
            }
            event => {
                let key = (event.doc_id().to_string(), event.chunk_index());
                self.pending.insert(key, event);
                self.pending.len() >= 512
            }
        }
    }

    /// Drain as one batched write per document (multi-row upserts,
    /// chunked at 500 rows/statement) plus one delete per deleted doc.
    pub fn drain(&mut self) -> Vec<DbWrite> {
        let mut by_doc: std::collections::HashMap<String, Vec<ManifestEvent>> =
            std::collections::HashMap::new();
        for ((doc, _), event) in self.pending.drain() {
            by_doc.entry(doc).or_default().push(event);
        }
        let mut out: Vec<DbWrite> = by_doc
            .into_values()
            .map(|events| manifest_batch_write(&events, &self.model))
            .collect();
        for doc_id in self.deleted.drain(..) {
            out.push(DbWrite::sql(
                "DELETE FROM chunk_manifest WHERE doc_id = $1",
                vec![p_text(&doc_id)],
            ));
        }
        out
    }
}

/// One document's manifest rows as multi-row upserts (500 rows per
/// statement). Status/error/model per row; timestamps derive from
/// the row status, matching `manifest_write` semantics.
pub fn manifest_batch_write(events: &[ManifestEvent], model: &str) -> DbWrite {
    let mut writes = Vec::new();
    for chunk in events.chunks(500) {
        let mut sql = String::from(
            "INSERT INTO chunk_manifest (doc_id, chunk_index, status, started_at, finished_at, error, model) VALUES ",
        );
        let mut params: Vec<DbParam> = Vec::with_capacity(chunk.len() * 5);
        for (i, event) in chunk.iter().enumerate() {
            let base = i * 5;
            if i > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&format!(
                "(${}, ${}, ${}, now(), CASE WHEN ${} IN ('done', 'failed') THEN now() END, ${}, ${})",
                base + 1,
                base + 2,
                base + 3,
                base + 3,
                base + 4,
                base + 5
            ));
            let error = match event {
                ManifestEvent::Failed { error, .. } => Some(error.clone()),
                _ => None,
            };
            params.push(p_text(event.doc_id()));
            params.push(DbParam::int(event.chunk_index() as i64));
            params.push(p_text(event.status()));
            params.push(DbParam::text_opt(error));
            params.push(p_text(model));
        }
        sql.push_str(
            " ON CONFLICT (doc_id, chunk_index) DO UPDATE SET status = EXCLUDED.status, \
             started_at = CASE WHEN EXCLUDED.status = 'pending' THEN now() \
             ELSE COALESCE(chunk_manifest.started_at, now()) END, \
             finished_at = CASE WHEN EXCLUDED.status IN ('done', 'failed') THEN now() \
             WHEN EXCLUDED.status = 'pending' THEN NULL ELSE chunk_manifest.finished_at END, \
             error = EXCLUDED.error, model = EXCLUDED.model",
        );
        writes.push(DbWrite::sql(sql, params));
    }
    DbWrite::Batch(writes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn ts() -> chrono::DateTime<chrono::Utc> {
        chrono::Utc.with_ymd_and_hms(2026, 11, 30, 12, 0, 0).unwrap()
    }

    fn sql_of(w: &DbWrite) -> &str {
        match w {
            DbWrite::Sql { sql, .. } => sql,
            DbWrite::Batch(_) | DbWrite::Snapshot { .. } | DbWrite::UsageDelta { .. } => {
                panic!("expected a single statement")
            }
        }
    }

    fn params_of(w: &DbWrite) -> usize {
        match w {
            DbWrite::Sql { params, .. } => params.len(),
            DbWrite::Batch(_) | DbWrite::Snapshot { .. } | DbWrite::UsageDelta { .. } => {
                panic!("expected a single statement")
            }
        }
    }

    #[test]
    fn user_upsert_is_idempotent_and_covers_password_hash() {
        let u = UserSnapshot {
            id: "u-1".into(),
            email: "a@x.test".into(),
            password_hash: "$argon2id$v=19$abc".into(),
            created_at: ts(),
            role: "admin".into(),
        };
        let w = upsert_user(&u);
        assert!(sql_of(&w).contains("ON CONFLICT (id) DO UPDATE"));
        assert!(sql_of(&w).contains("password_hash"));
        assert_eq!(params_of(&w), 5);
    }

    #[test]
    fn thread_upsert_writes_messages_as_indexed_rows() {
        let t = ChatThread {
            id: "t-1".into(),
            owner_email: "a@x.test".into(),
            matter_id: Some("m-1".into()),
            matter_ids: vec!["m-1".into()],
            title: "hello".into(),
            messages: vec![ChatMessage::user("hi", vec!["doc-1".into()])],
            events: vec![],
            profile: "full".into(),
            created_at: ts(),
            updated_at: ts(),
        };
        let w = upsert_thread(&t);
        let DbWrite::Batch(parts) = w else {
            panic!("thread upsert must be a batch");
        };
        // 1 thread row + 1 message delete + 1 message insert.
        assert_eq!(parts.len(), 3);
        assert!(sql_of(&parts[0]).contains("INSERT INTO agent_chats"));
        assert!(sql_of(&parts[1]).contains("DELETE FROM chat_messages"));
        assert!(sql_of(&parts[2]).contains("INSERT INTO chat_messages"));
        assert_eq!(params_of(&parts[2]), 14);
    }

    #[test]
    fn relation_id_is_stable_and_distinguishes_descriptions() {
        let a = relation_id("A", "B", "owes");
        let b = relation_id("A", "B", "owes");
        let c = relation_id("A", "B", "paid");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 64);
    }

    #[test]
    fn snapshot_graph_replaces_both_tables_atomically() {
        let w = snapshot_graph(
            &[Entity {
                name: "E".into(),
                kind: "court".into(),
                description: "d".into(),
                chunk_ids: vec![],
            }],
            &[],
            1,
        );
        let DbWrite::Snapshot { writes: parts, .. } = w else {
            panic!("snapshot must be generation-guarded");
        };
        assert!(sql_of(&parts[0]).contains("DELETE FROM graph_relations"));
        assert!(sql_of(&parts[1]).contains("DELETE FROM graph_entities"));
        assert_eq!(parts.len(), 3);
    }

    #[test]
    fn enum_strings_match_the_json_forms() {
        assert_eq!(kind_str(TreatmentKind::Followed), "followed");
        assert_eq!(v2_kind_str(StoredV2Kind::Reversed), "reversed");
        assert_eq!(doc_status_str(DocStatus::Failed), "failed");
    }

    #[test]
    fn manifest_write_covers_all_four_statuses_idempotently() {
        let pending = manifest_write(
            &ManifestEvent::Pending { doc_id: "d-1".into(), chunk_index: 2 },
            "bge-m3",
        );
        assert!(sql_of(&pending).contains("INSERT INTO chunk_manifest"));
        assert!(sql_of(&pending).contains("'pending'"));
        assert!(sql_of(&pending).contains("ON CONFLICT (doc_id, chunk_index)"));
        assert_eq!(params_of(&pending), 3);

        let processing = manifest_write(
            &ManifestEvent::Processing { doc_id: "d-1".into(), chunk_index: 2 },
            "bge-m3",
        );
        assert!(sql_of(&processing).contains("'processing'"));
        assert_eq!(params_of(&processing), 3);

        let done = manifest_write(
            &ManifestEvent::Done { doc_id: "d-1".into(), chunk_index: 2 },
            "bge-m3",
        );
        assert!(sql_of(&done).contains("'done'"));
        assert_eq!(params_of(&done), 3);

        let failed = manifest_write(
            &ManifestEvent::Failed {
                doc_id: "d-1".into(),
                chunk_index: 2,
                error: "boom".into(),
            },
            "bge-m3",
        );
        assert!(sql_of(&failed).contains("'failed'"));
        assert_eq!(params_of(&failed), 4);
    }

    #[test]
    fn manifest_deleted_event_removes_all_rows_for_the_document() {
        let w = manifest_write(
            &ManifestEvent::Deleted { doc_id: "d-1".into() },
            "bge-m3",
        );
        assert!(sql_of(&w).contains("DELETE FROM chunk_manifest WHERE doc_id = $1"));
        assert_eq!(params_of(&w), 1);
    }
    #[test]
    fn manifest_batch_coalesces_three_events_per_chunk_into_one_write_per_doc() {
        let mut batcher = ManifestBatcher::new("bge-m3");
        for i in 0..100 {
            batcher.push(ManifestEvent::Pending { doc_id: "d1".into(), chunk_index: i });
            batcher.push(ManifestEvent::Processing { doc_id: "d1".into(), chunk_index: i });
            batcher.push(ManifestEvent::Done { doc_id: "d1".into(), chunk_index: i });
        }
        let writes = batcher.drain();
        assert_eq!(writes.len(), 1, "one batched write for the document");
        let DbWrite::Batch(parts) = &writes[0] else { panic!("batch") };
        assert_eq!(parts.len(), 1, "one multi-row statement, not 300");
        assert_eq!(params_of(&parts[0]), 500, "100 rows x 5 params");
        assert!(batcher.drain().is_empty());
    }

    #[test]
    fn snapshot_carries_generation_guard() {
        let w = snapshot_graph(&[], &[], 7);
        let DbWrite::Snapshot { key, generation, writes } = w else {
            panic!("snapshot must be generation-guarded");
        };
        assert_eq!(key, "graph");
        assert_eq!(generation, 7);
        assert!(matches!(&writes[0], DbWrite::Sql { sql, .. } if sql.contains("DELETE FROM graph_relations")));
    }

    #[test]
    fn snapshot_inserts_are_multi_row_batches_of_500() {
        let entities: Vec<Entity> = (0..1200)
            .map(|i| Entity {
                name: format!("E{i}"),
                kind: "court".into(),
                description: "d".into(),
                chunk_ids: vec![],
            })
            .collect();
        let w = snapshot_graph(&entities, &[], 1);
        let DbWrite::Snapshot { writes: parts, .. } = w else { panic!("snapshot") };
        // 2 deletes + ceil(1200/500)=3 multi-row inserts.
        assert_eq!(parts.len(), 5, "1200 rows must batch, not 1200 statements");
        assert_eq!(params_of(&parts[2]), 2000, "500 rows x 4 params");
        assert_eq!(params_of(&parts[4]), 800, "200 rows x 4 params");
        assert!(sql_of(&parts[2]).contains("$2000::jsonb"), "{}", sql_of(&parts[2]));
    }


    #[test]
    fn usage_delta_sql_adds_instead_of_replacing() {
        let sql = usage_delta_sql();
        assert!(sql.contains("billing_usage.llm_prompt_tokens + EXCLUDED.llm_prompt_tokens"), "{sql}");
        assert!(sql.contains("billing_usage.embedding_tokens + EXCLUDED.embedding_tokens"), "{sql}");
        assert!(sql.contains("WHERE billing_usage.period_start <="), "{sql}");
    }
}
