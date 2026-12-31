//! Single-writer lock for blue-green deploys (audit A1 residual).
//!
//! During a blue-green warm-up two server processes share one data
//! directory and one Postgres. Targeted PG writes + the snapshot
//! generation guard (B1) made that mostly safe, but whole-file
//! JSON stores and the periodic snapshot saver still let the stale
//! process overwrite the new one's state (and vice versa).
//!
//! Now the first process to take `<data_dir>/.writer.lock`
//! (flock via `File::try_lock`, released by the OS on exit) is the
//! writer. A second process starts STANDBY: JSON store writes are
//! refused (json_store) and the periodic snapshot saver is skipped,
//! so it can warm up and answer /health (`"standby": true`)
//! without touching shared files. It polls the lock every second
//! and promotes itself the moment the old process exits — the
//! deploy flips nginx, stops old, and the new process becomes
//! writer within ~1s. PG targeted writes are not gated (they are
//! row-level and generation-guarded); JSON mutations accepted in
//! the brief standby-with-traffic window persist on the next save
//! after promotion. `LEGAL_RAG_WRITER_LOCK=off` disables (tests /
//! deliberate multi-writer setups).

use std::fs::File;
use std::path::{Path, PathBuf};

pub struct WriterLock {
    path: PathBuf,
    file: Option<File>,
    pub standby: bool,
}

impl WriterLock {
    /// Take the writer lock in `data_dir`, or start standby.
    pub fn acquire(data_dir: &Path) -> Self {
        if std::env::var("LEGAL_RAG_WRITER_LOCK").as_deref() == Ok("off") {
            return Self { path: PathBuf::new(), file: None, standby: false };
        }
        let _ = std::fs::create_dir_all(data_dir);
        let path = data_dir.join(".writer.lock");
        let mut lock = Self { path, file: None, standby: true };
        lock.try_promote();
        crate::json_store::set_standby_dir(lock.standby.then(|| data_dir.to_path_buf()));
        if lock.standby {
            tracing::warn!(
                path = %lock.path.display(),
                "STANDBY: another process holds the single-writer lock; \
                 JSON writes refused and snapshot saver skipped until it exits"
            );
        } else {
            tracing::info!(path = %lock.path.display(), "single-writer lock acquired");
        }
        lock
    }

    /// Try to become the writer. Returns true when this process
    /// holds the lock (already did, or just promoted).
    pub fn try_promote(&mut self) -> bool {
        if !self.standby {
            return true;
        }
        if self.path.as_os_str().is_empty() {
            self.standby = false;
            return true;
        }
        let file = match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&self.path)
        {
            Ok(f) => f,
            Err(e) => {
                tracing::error!(path = %self.path.display(), error = %e, "writer lock file cannot open; staying standby");
                return false;
            }
        };
        match file.try_lock() {
            Ok(()) => {
                use std::io::Write;
                let mut f = file;
                let _ = f.set_len(0);
                let _ = writeln!(f, "{}", std::process::id());
                self.file = Some(f);
                self.standby = false;
                crate::json_store::set_standby_dir(None);
                true
            }
            Err(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_process_is_standby_until_first_exits() {
        let dir = std::env::temp_dir().join(format!(
            "writer-lock-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let first = WriterLock::acquire(&dir);
        assert!(!first.standby);
        assert!(!crate::json_store::is_standby());
        let mut second = WriterLock::acquire(&dir);
        assert!(second.standby, "second holder must start standby");
        assert!(crate::json_store::is_standby());
        assert!(!second.try_promote(), "cannot promote while first lives");
        // JSON writes are refused while standby.
        assert!(crate::json_store::write(&dir.join("x.json"), b"{}", false).is_err());
        drop(first);
        assert!(second.try_promote(), "promotes once first exits");
        assert!(!crate::json_store::is_standby());
        crate::json_store::write(&dir.join("x.json"), b"{}", false).unwrap();
        drop(second);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
