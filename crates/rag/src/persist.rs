//! Disk persistence for the in-memory stores.
//!
//! Layout under `LEGAL_RAG_DATA_DIR` (default `./data`):
//!
//! - `chunks.json` — `Vec<ChunkRecord>` (only when the in-memory vector
//!   store is used; SereneDB persists itself)
//! - `graph.json` — `{ entities, relations }`
//! - `documents.json` — `{ documents, status }` (doc registry)
//! - `users.json` — `Vec<User>` (written by the auth crate's helper)
//!
//! JSON is used so snapshots stay human-inspectable. Writes are atomic
//! (temp file + rename) so a crash mid-save never corrupts the last good
//! snapshot.

use std::path::{Path, PathBuf};

use legal_rag_common::{Error, Result};
use serde::{de::DeserializeOwned, Serialize};

/// Data directory from `LEGAL_RAG_DATA_DIR`, default `./data`.
pub fn data_dir() -> PathBuf {
    std::env::var("LEGAL_RAG_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("./data"))
}

/// Atomically write `value` as pretty JSON to `dir/name`.
pub fn save_json<T: Serialize>(dir: &Path, name: &str, value: &T) -> Result<()> {
    std::fs::create_dir_all(dir)
        .map_err(|e| Error::Storage(format!("create data dir: {e}")))?;
    // Pid-unique tmp: two processes (blue-green) never share a tmp name.
    let tmp = dir.join(format!("{name}.tmp-{}", std::process::id()));
    let final_path = dir.join(name);
    let bytes =
        serde_json::to_vec(value).map_err(|e| Error::Storage(format!("encode {name}: {e}")))?;
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)
            .map_err(|e| Error::Storage(format!("write {name}: {e}")))?;
        f.write_all(&bytes)
            .and_then(|_| f.sync_all())
            .map_err(|e| Error::Storage(format!("write {name}: {e}")))?;
    }
    std::fs::rename(&tmp, &final_path).map_err(|e| Error::Storage(format!("commit {name}: {e}")))?;
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Load `dir/name` if it exists; `Ok(None)` when there's no snapshot yet.
pub fn load_json<T: DeserializeOwned>(dir: &Path, name: &str) -> Result<Option<T>> {
    load_json_inner(dir, name, true)
}

/// Read-only load for a standby process (I7): corrupt bytes are
/// reported, never quarantined — the writer owns the file.
pub fn load_json_readonly<T: DeserializeOwned>(dir: &Path, name: &str) -> Result<Option<T>> {
    load_json_inner(dir, name, false)
}

fn load_json_inner<T: DeserializeOwned>(
    dir: &Path,
    name: &str,
    quarantine: bool,
) -> Result<Option<T>> {
    let path = dir.join(name);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Storage(format!("read {name}: {e}"))),
    };
    match serde_json::from_slice(&bytes) {
        Ok(v) => Ok(Some(v)),
        Err(e) if !quarantine => Err(Error::Storage(format!(
            "decode {name}: {e}; standby read-only load left the writer's file untouched"
        ))),
        Err(e) => {
            // Quarantine, never leave corrupt bytes where the next
            // snapshot save would overwrite them (audit finding 11).
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let quarantine = dir.join(format!("{name}.corrupt-{secs}"));
            let _ = std::fs::rename(&path, &quarantine);
            Err(Error::Storage(format!(
                "decode {name}: {e}; quarantined to {}",
                quarantine.display()
            )))
        }
    }
}
