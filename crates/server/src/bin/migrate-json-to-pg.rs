//! One-time migration: JSON snapshot files -> Postgres system DB.
//!
//! Usage (on the backend, after the RDS instance exists):
//!
//! ```text
//! DATABASE_URL=postgres://<user>:<password>@<rds-endpoint>:5432/<db> \
//!   migrate-json-to-pg [--data-dir ./data] [--schema-only] [--skip-schema]
//! ```
//!
//! Steps: apply `migrations/001_system_db.sql` +
//! `002_case_management.sql`, then parse each JSON
//! file in the data dir and upsert its rows. Every write is an
//! idempotent upsert, so re-running is safe — with one caveat: run it
//! once, BEFORE the server first boots on Postgres. After the server
//! is live on Postgres the JSON files are stale, and re-migrating
//! them would clobber newer rows.
//!
//! Exit codes: 0 = every row migrated; 2 = some rows could not be
//! mapped (the rest migrated — see the printed list); 1 = hard
//! failure (no DB, schema error, a write failed).

use std::path::PathBuf;

use legal_rag_server::db::{self, SCHEMA_SQL};
use legal_rag_server::db_migrate::MIGRATION_FILES;

#[tokio::main]
async fn main() {
    let mut data_dir: Option<PathBuf> = None;
    let mut schema_only = false;
    let mut skip_schema = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                data_dir = args.next().map(PathBuf::from);
            }
            "--schema-only" => schema_only = true,
            "--skip-schema" => skip_schema = true,
            "--help" | "-h" => {
                println!(
                    "migrate-json-to-pg [--data-dir ./data] [--schema-only] [--skip-schema]\n\
                     Reads DATABASE_URL from the environment."
                );
                return;
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(1);
            }
        }
    }
    let data_dir = data_dir
        .or_else(|| std::env::var("LEGAL_RAG_DATA_DIR").ok().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("./data"));

    let database_url = match db::database_url_from_env() {
        Ok(u) => u,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };

    if let Err(e) = run(&database_url, &data_dir, schema_only, skip_schema).await {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

async fn run(
    database_url: &str,
    data_dir: &std::path::Path,
    schema_only: bool,
    skip_schema: bool,
) -> Result<(), String> {
    let (mut client, connection) = tokio_postgres::connect(database_url, tokio_postgres::NoTls)
        .await
        // Never print the raw URL: it carries the database password.
        // The redacted form keeps host/database for debugging.
        .map_err(|e| format!("cannot connect to {}: {e}", db::redact_database_url(database_url)))?;
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            eprintln!("system-db connection ended: {e}");
        }
    });

    if !skip_schema {
        client
            .batch_execute(SCHEMA_SQL)
            .await
            .map_err(|e| format!("schema apply failed: {e}"))?;
        println!("schema applied (migrations/001_system_db.sql + 002_case_management.sql)");
    }
    if schema_only {
        return Ok(());
    }

    let mut total_rows = 0usize;
    let mut total_writes = 0usize;
    let mut all_unmapped: Vec<String> = Vec::new();
    for (file, parse) in MIGRATION_FILES {
        let path = data_dir.join(file);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!("{file:<22} skip (missing)");
                continue;
            }
            Err(e) => {
                return Err(format!("cannot read {}: {e}", path.display()));
            }
        };
        let parsed = parse(&text);
        for w in &parsed.writes {
            db::execute(&mut client, w)
                .await
                .map_err(|e| {
                    format!("{}: write failed: {}", parsed.table, db::db_error_detail(&e))
                })?;
            total_writes += 1;
        }
        total_rows += parsed.rows;
        all_unmapped.extend(parsed.unmapped.iter().cloned());
        println!(
            "{:<22} rows={:<6} writes={:<6} unmapped={}",
            parsed.table,
            parsed.rows,
            parsed.writes.len(),
            parsed.unmapped.len()
        );
    }

    println!("total: {total_rows} rows, {total_writes} writes");
    if all_unmapped.is_empty() {
        println!("all rows migrated");
        Ok(())
    } else {
        println!("UNMAPPED ROWS (not migrated):");
        for u in &all_unmapped {
            println!("  - {u}");
        }
        // Distinct exit code: the migration itself worked, but some
        // rows did not map — the operator decides whether to fix the
        // source JSON and re-run, or accept the loss.
        std::process::exit(2);
    }
}
