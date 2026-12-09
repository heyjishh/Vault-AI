//! PhasecStore: the only S3/filesystem access path for Phase C
//! stages. Piece A owns this abstraction; piece B codes against it
//! and adds no direct S3 calls of its own (S3Store below wraps the
//! production S3Source). Tests use LocalStore over temp dirs.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use async_trait::async_trait;
use legal_rag_ingest::s3::S3Source;
use serde::de::DeserializeOwned;
use serde::Serialize;

/// Blob store for shard artifacts, keyed by slash-separated paths
/// (see contracts.rs for the layout).
#[async_trait]
pub trait PhasecStore: Send + Sync {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;
    async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<()>;
    async fn exists(&self, key: &str) -> Result<bool> {
        Ok(self.get(key).await?.is_some())
    }
    /// Keys under a prefix, sorted.
    async fn list(&self, prefix: &str) -> Result<Vec<String>>;
    /// Upload a local file (multipart on S3). Default: read into
    /// memory and put — only correct for small files; S3Store
    /// overrides with streaming multipart.
    async fn put_file(&self, key: &str, path: &Path) -> Result<()> {
        let bytes = tokio::fs::read(path)
            .await
            .with_context(|| format!("read {}", path.display()))?;
        self.put(key, bytes).await
    }
    /// Open an object as a streaming reader (no local
    /// materialization). Returns None when the key is absent.
    /// Default via get(); S3Store overrides with a true S3 body
    /// stream, LocalStore with a file handle.
    async fn get_stream(
        &self,
        key: &str,
    ) -> Result<Option<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>>> {
        match self.get(key).await? {
            Some(bytes) => Ok(Some(Box::pin(std::io::Cursor::new(bytes)))),
            None => Ok(None),
        }
    }
    /// Download to a local file (bounded memory). Returns false
    /// when the key is absent. Default via get(); S3Store
    /// overrides with a streamed download.
    async fn get_to_file(&self, key: &str, path: &Path) -> Result<bool> {
        match self.get(key).await? {
            Some(bytes) => {
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                tokio::fs::write(path, bytes).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

/// Read a JSONL file into rows; a missing file reads as empty.
pub async fn read_jsonl<T: DeserializeOwned>(store: &dyn PhasecStore, key: &str) -> Result<Vec<T>> {
    let Some(bytes) = store.get(key).await? else {
        return Ok(Vec::new());
    };
    let text = String::from_utf8(bytes).with_context(|| format!("{key} is not UTF-8"))?;
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let row: T = serde_json::from_str(line)
            .with_context(|| format!("{key} line {} does not parse", i + 1))?;
        out.push(row);
    }
    Ok(out)
}

/// Serialize rows to JSONL bytes (one JSON object per line,
/// trailing newline). Byte-deterministic for deterministic row
/// order: struct field order is fixed by serde derive.
pub fn jsonl_bytes<T: Serialize>(rows: &[T]) -> Result<Vec<u8>> {
    let mut buf = String::new();
    for row in rows {
        buf.push_str(&serde_json::to_string(row)?);
        buf.push('\n');
    }
    Ok(buf.into_bytes())
}

/// Write rows as JSONL (whole-file replace; stages rewrite their
/// outputs atomically-by-replacement so re-runs are idempotent).
pub async fn write_jsonl<T: Serialize>(
    store: &dyn PhasecStore,
    key: &str,
    rows: &[T],
) -> Result<()> {
    store.put(key, jsonl_bytes(rows)?).await
}

/// Filesystem-backed store (tests, local runs).
#[derive(Debug, Clone)]
pub struct LocalStore {
    root: PathBuf,
}

impl LocalStore {
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self { root: root.as_ref().to_path_buf() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path(&self, key: &str) -> PathBuf {
        let mut p = self.root.clone();
        for part in key.split('/').filter(|s| !s.is_empty() && *s != "..") {
            p.push(part);
        }
        p
    }
}

#[async_trait]
impl PhasecStore for LocalStore {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        match tokio::fs::read(self.path(key)).await {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("read {key}")),
        }
    }

    async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
        let path = self.path(key);
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        // Write-then-rename so a crash never leaves a torn file.
        let tmp = path.with_extension("tmp");
        tokio::fs::write(&tmp, &bytes).await?;
        tokio::fs::rename(&tmp, &path).await?;
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let base = self.path(prefix);
        let mut out = Vec::new();
        collect_files(&base, &self.root, &mut out).await?;
        out.sort();
        Ok(out)
    }

    async fn get_stream(
        &self,
        key: &str,
    ) -> Result<Option<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>>> {
        match tokio::fs::File::open(self.path(key)).await {
            Ok(f) => Ok(Some(Box::pin(f))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("open {key}")),
        }
    }
}

async fn collect_files(dir: &Path, root: &Path, out: &mut Vec<String>) -> Result<()> {
    let mut rd = match tokio::fs::read_dir(dir).await {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    while let Some(entry) = rd.next_entry().await? {
        let path = entry.path();
        if path.is_dir() {
            Box::pin(collect_files(&path, root, out)).await?;
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

/// S3-backed store over the production S3Source. Not exercised in
/// tests (no AWS calls in piece B); the executor piece wires it.
pub struct S3Store {
    source: S3Source,
}

impl S3Store {
    pub fn new(source: S3Source) -> Self {
        Self { source }
    }

    /// Connect to a bucket (CLI --s3 path).
    pub async fn connect(bucket: &str, region: &str) -> Result<Self> {
        Ok(Self::new(S3Source::connect(bucket, region).await?))
    }

    pub fn bucket(&self) -> &str {
        self.source.bucket()
    }

    pub fn region(&self) -> &str {
        self.source.region()
    }
}

#[async_trait]
impl PhasecStore for S3Store {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        // download_opt detects NoSuchKey via the SDK service
        // error; a missing key is absence, not failure.
        Ok(self.source.download_opt(key).await?)
    }

    async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
        self.source.put(key, bytes).await.map_err(Into::into)
    }

    async fn put_file(&self, key: &str, path: &Path) -> Result<()> {
        self.source.put_file_multipart(key, path).await.map_err(Into::into)
    }

    async fn get_to_file(&self, key: &str, path: &Path) -> Result<bool> {
        self.source.download_to_file(key, path).await.map_err(Into::into)
    }

    async fn get_stream(
        &self,
        key: &str,
    ) -> Result<Option<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>>> {
        Ok(self.source.download_stream(key).await?)
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let mut keys = self.source.list_keys(prefix).await?;
        keys.sort();
        Ok(keys)
    }
}
