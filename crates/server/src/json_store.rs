//! Shared JSON store IO (audit finding 11).
//!
//! Every JSON-backed store used to load with
//! `read().ok().and_then(parse.ok()).unwrap_or_default()`: a corrupt
//! file silently became an EMPTY store, and the next save overwrote
//! the only copy with that empty state. Now:
//! - missing file = empty store (first boot);
//! - unreadable/corrupt file = quarantine rename
//!   (`<name>.corrupt-<unix>`) + panic. Boot fails loud, the bytes
//!   survive for recovery, and nothing can empty-overwrite them.
//! - writes are atomic: pid-unique tmp file, fsync, rename, fsync
//!   of the parent directory. `private` stores (OAuth tokens,
//!   confidential vault) are written 0600.
//! - a standby process (blue-green warm-up, see writer_lock) must
//!   not write at all: its in-memory state is stale by definition.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;

/// Data dir this process is standby for, if any. Scoped to the
/// locked directory so unrelated paths (tests, other data dirs)
/// are never refused.
static STANDBY_DIR: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Mark this process standby (read-only) for `dir`, or writer
/// (None). Set by the writer lock in main.
pub fn set_standby_dir(dir: Option<PathBuf>) {
    *STANDBY_DIR.lock().unwrap() = dir;
}

pub fn is_standby() -> bool {
    STANDBY_DIR.lock().unwrap().is_some()
}

/// Serializes tests that flip the process-global standby flag.
#[cfg(test)]
pub(crate) fn standby_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn standby_refuses(path: &Path) -> bool {
    match &*STANDBY_DIR.lock().unwrap() {
        Some(dir) => path.starts_with(dir),
        None => false,
    }
}

/// Load a JSON store file. Panics (after quarantining the file)
/// when it exists but cannot be read or parsed.
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> T {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return T::default(),
        Err(e) => panic!("json store {}: cannot read: {e}", path.display()),
    };
    match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) if standby_refuses(path) => {
            // I7: standby load is read-only. The writer owns this
            // file; renaming it aside would break the writer and
            // lose the only copy. Fail loud, bytes untouched — the
            // writer (or the operator) deals with the corruption.
            panic!(
                "json store {} is corrupt ({e}); standby process must not                  quarantine the writer's file — refusing to start empty",
                path.display()
            );
        }
        Err(e) => {
            let quarantine = quarantine_path(path);
            let renamed = std::fs::rename(path, &quarantine);
            panic!(
                "json store {} is corrupt ({e}); quarantined to {} ({:?}). \
                 Restore or remove it, then restart — refusing to start \
                 empty and overwrite it",
                path.display(),
                quarantine.display(),
                renamed.map(|_| "renamed").unwrap_or("RENAME FAILED")
            );
        }
    }
}

fn next_counter() -> u64 {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn quarantine_path(path: &Path) -> PathBuf {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "store.json".to_string());
    // Unique per call: two quarantines in one second (or two
    // processes) must never overwrite each other's bytes.
    path.with_file_name(format!(
        "{name}.corrupt-{secs}-{}-{}",
        std::process::id(),
        next_counter()
    ))
}

/// Tmp name unique per call (pid + counter, I6): concurrent
/// writes to the same file in one process, and blue-green
/// processes sharing a data dir, never share a tmp file.
fn tmp_path_for(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "store.json".to_string());
    path.with_file_name(format!("{name}.tmp-{}-{}", std::process::id(), next_counter()))
}

/// Atomic write: tmp (unique per call, pid+counter) + fsync +
/// rename + parent-dir fsync.
pub fn write(path: &Path, bytes: &[u8], private: bool) -> Result<(), String> {
    if standby_refuses(path) {
        return Err(format!(
            "standby process must not write {} (single-writer lock held by another process)",
            path.display()
        ));
    }
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let tmp = tmp_path_for(path);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&tmp)
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    // A leftover tmp from a crashed run may carry looser perms.
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    f.write_all(bytes)
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    drop(f);
    std::fs::rename(&tmp, path).map_err(|e| format!("commit {}: {e}", path.display()))?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Serialize + write, logging instead of failing (the fire-and-
/// forget save() shape most stores have). Errors are never silent.
pub fn save<T: serde::Serialize>(path: &Path, value: &T, private: bool) {
    match serde_json::to_vec(value).map_err(|e| e.to_string()).and_then(|b| write(path, &b, private)) {
        Ok(()) => {}
        Err(e) => tracing::error!(path = %path.display(), error = %e, "json store save failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("json-store-{tag}-{}.json", std::process::id()))
    }

    #[test]
    fn missing_file_is_empty_and_roundtrip_is_atomic() {
        let path = tmp_path("roundtrip");
        let _ = std::fs::remove_file(&path);
        let v: Vec<String> = load(&path);
        assert!(v.is_empty());
        write(&path, b"[\"a\"]", false).unwrap();
        let v: Vec<String> = load(&path);
        assert_eq!(v, vec!["a".to_string()]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn corrupt_file_quarantines_and_panics_instead_of_emptying() {
        let path = tmp_path("corrupt");
        std::fs::write(&path, b"{not json").unwrap();
        let result = std::panic::catch_unwind(|| load::<Vec<String>>(&path));
        assert!(result.is_err(), "corrupt store must fail loud");
        assert!(!path.exists(), "corrupt file must be moved aside, not left to overwrite");
        let quarantined: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(&format!("json-store-corrupt-{}.json.corrupt-", std::process::id()))
            })
            .collect();
        assert_eq!(quarantined.len(), 1);
        assert_eq!(std::fs::read(quarantined[0].path()).unwrap(), b"{not json");
        let _ = std::fs::remove_file(quarantined[0].path());
    }

    #[test]
    fn standby_load_is_read_only_and_never_quarantines() {
        // I7: a standby process must not rename the writer's file,
        // even when it is corrupt — it fails loud, bytes untouched.
        let _guard = standby_test_lock();
        let dir = std::env::temp_dir().join(format!(
            "json-store-standby-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("store.json");
        std::fs::write(&path, b"{not json").unwrap();
        set_standby_dir(Some(dir.clone()));
        let result = std::panic::catch_unwind(|| load::<Vec<String>>(&path));
        set_standby_dir(None);
        assert!(result.is_err(), "corrupt store must still fail loud");
        assert!(path.exists(), "standby load must not rename the writer's file");
        assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["store.json".to_string()], "no quarantine file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tmp_names_are_unique_per_call() {
        // I6: pid-only tmp names collide for concurrent writes to
        // the same file inside one process.
        let path = tmp_path("unique");
        let a = tmp_path_for(&path);
        let b = tmp_path_for(&path);
        assert_ne!(a, b);
        assert!(a.to_string_lossy().contains(&std::process::id().to_string()));
        // Quarantine names are unique per call too.
        assert_ne!(quarantine_path(&path), quarantine_path(&path));
    }

    #[test]
    fn concurrent_writes_to_same_file_all_succeed() {
        let path = tmp_path("concurrent");
        let _ = std::fs::remove_file(&path);
        let mut handles = Vec::new();
        for i in 0..8 {
            let path = path.clone();
            handles.push(std::thread::spawn(move || {
                write(&path, format!("[{i}]").as_bytes(), false)
            }));
        }
        for h in handles {
            h.join().unwrap().unwrap();
        }
        let v: Vec<i64> = load(&path);
        assert_eq!(v.len(), 1, "final file is one complete write: {v:?}");
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn private_write_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let path = tmp_path("private");
        let _ = std::fs::remove_file(&path);
        write(&path, b"{}", true).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_file(&path);
    }
}
