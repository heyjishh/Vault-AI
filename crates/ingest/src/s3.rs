//! S3 object source for the vault.

use aws_config::BehaviorVersion;
use aws_sdk_s3::config::Region;
use aws_sdk_s3::Client;
use legal_rag_common::{Error, Result};
use tracing::info;

/// Lists and downloads objects from an S3 bucket.
#[derive(Clone)]
pub struct S3Source {
    client: Client,
    bucket: String,
    region: String,
    endpoint_url: Option<String>,
}

impl S3Source {
    pub async fn connect(bucket: &str, region: &str) -> Result<Self> {
        Self::connect_with_endpoint(bucket, region, None).await
    }

    /// Connect to an S3-compatible store. With `endpoint_url` set
    /// (Cloudflare R2, MinIO, …), the SDK client is built with that
    /// endpoint and path-style addressing forced, so requests go to
    /// `<endpoint>/<bucket>/<key>` instead of
    /// `<bucket>.s3.<region>.amazonaws.com/<key>`. Region is still
    /// required: it scopes request signing (R2 users set it to
    /// `auto`). With `None`, behavior is stock AWS, unchanged.
    pub async fn connect_with_endpoint(
        bucket: &str,
        region: &str,
        endpoint_url: Option<&str>,
    ) -> Result<Self> {
        let sdk_config = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new(region.to_string()))
            .load()
            .await;
        let client = match endpoint_url {
            Some(url) => {
                let conf = aws_sdk_s3::config::Builder::from(&sdk_config)
                    .endpoint_url(url.to_string())
                    .force_path_style(true)
                    .build();
                Client::from_conf(conf)
            }
            None => Client::new(&sdk_config),
        };
        Ok(Self {
            client,
            bucket: bucket.to_string(),
            region: region.to_string(),
            endpoint_url: endpoint_url.map(|u| u.to_string()),
        })
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// Same client/region/endpoint, pointed at a different bucket.
    /// Lets one call address another bucket without reconnecting or
    /// restarting (the ingest endpoint's `bucket` query param).
    pub fn with_bucket(&self, bucket: &str) -> Self {
        Self {
            client: self.client.clone(),
            bucket: bucket.to_string(),
            region: self.region.clone(),
            endpoint_url: self.endpoint_url.clone(),
        }
    }

    pub fn region(&self) -> &str {
        &self.region
    }

    pub fn endpoint_url(&self) -> Option<&str> {
        self.endpoint_url.as_deref()
    }

    /// Retry wrapper for transient dispatch/connection failures
    /// (the cell egress proxy intermittently refuses CONNECTs;
    /// the SDK's own retries exhaust before the proxy recovers).
    /// Service errors (NoSuchKey, AccessDenied, …) are NOT
    /// retried here — callers handle those.
    async fn retry_transient<T, E, F, Fut>(
        &self,
        mut f: F,
    ) -> std::result::Result<T, aws_sdk_s3::error::SdkError<E>>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, aws_sdk_s3::error::SdkError<E>>>,
    {
        let mut delay_ms = 500u64;
        for attempt in 0..7 {
            match f().await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    use aws_sdk_s3::error::SdkError;
                    let transient = matches!(
                        e,
                        SdkError::DispatchFailure(_) | SdkError::TimeoutError(_)
                    ) || e.to_string().contains("dispatch failure");
                    if !transient || attempt == 6 {
                        return Err(e);
                    }
                    let jitter = (std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.subsec_nanos() as u64)
                        .unwrap_or(0)
                        % 250)
                        + 1;
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms + jitter)).await;
                    delay_ms = (delay_ms * 2).min(16_000);
                }
            }
        }
        unreachable!("retry loop always returns")
    }

    /// List object keys under a prefix (paginated).
    pub async fn list_keys(&self, prefix: &str) -> Result<Vec<String>> {
        let mut keys = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let token2 = token.clone();
            let resp = self
                .retry_transient(|| {
                    let mut req =
                        self.client.list_objects_v2().bucket(&self.bucket).prefix(prefix);
                    if let Some(t) = &token2 {
                        req = req.continuation_token(t.clone());
                    }
                    req.send()
                })
                .await
                .map_err(|e| Error::Upstream(format!("s3 list failed: {e}")))?;
            for obj in resp.contents() {
                if let Some(key) = obj.key() {
                    if !key.ends_with('/') {
                        keys.push(key.to_string());
                    }
                }
            }
            if resp.is_truncated() == Some(true) {
                token = resp.next_continuation_token().map(|s| s.to_string());
            } else {
                break;
            }
        }
        info!(bucket = %self.bucket, prefix = %prefix, count = keys.len(), "listed s3 objects");
        Ok(keys)
    }

    /// Upload one object fully from memory (used for Bedrock batch
    /// input JSONL).
    pub async fn put(&self, key: &str, body: Vec<u8>) -> Result<()> {
        self.retry_transient(|| {
            self.client
                .put_object()
                .bucket(&self.bucket)
                .key(key)
                .body(body.clone().into())
                .send()
        })
        .await
        .map_err(|e| Error::Upstream(format!("s3 put failed for {key}: {e}")))?;
        Ok(())
    }

    /// Download one object fully into memory.
    pub async fn download(&self, key: &str) -> Result<Vec<u8>> {
        self.download_opt(key)
            .await?
            .ok_or_else(|| Error::Upstream(format!("s3 get failed for {key}: NoSuchKey")))
    }

    /// Download one object, returning None when the key does not
    /// exist. Not-found is detected via the SDK service error
    /// (its Display is a generic "service error" that does not
    /// carry the NoSuchKey code as text).
    pub async fn download_opt(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let resp = match self
            .retry_transient(|| self.client.get_object().bucket(&self.bucket).key(key).send())
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                let not_found = e
                    .as_service_error()
                    .map(|se| se.is_no_such_key())
                    .unwrap_or(false);
                if not_found {
                    return Ok(None);
                }
                return Err(Error::Upstream(format!("s3 get failed for {key}: {e}")));
            }
        };
        let bytes = resp
            .body
            .collect()
            .await
            .map_err(|e| Error::Upstream(format!("s3 body read failed: {e}")))?
            .into_bytes()
            .to_vec();
        Ok(Some(bytes))
    }

    /// Stream one object to a local file (bounded memory).
    /// Returns false when the key does not exist. The body stream
    /// itself is not retried mid-flight (a torn download fails
    /// the call; callers retry the whole operation).
    pub async fn download_to_file(&self, key: &str, path: &std::path::Path) -> Result<bool> {
        use tokio::io::AsyncWriteExt;
        let resp = match self
            .retry_transient(|| self.client.get_object().bucket(&self.bucket).key(key).send())
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                let not_found = e
                    .as_service_error()
                    .map(|se| se.is_no_such_key())
                    .unwrap_or(false);
                if not_found {
                    return Ok(false);
                }
                return Err(Error::Upstream(format!("s3 get failed for {key}: {e}")));
            }
        };
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| Error::Upstream(format!("create {}: {e}", parent.display())))?;
        }
        let mut file = tokio::fs::File::create(path)
            .await
            .map_err(|e| Error::Upstream(format!("create {}: {e}", path.display())))?;
        let mut reader = resp.body.into_async_read();
        tokio::io::copy(&mut reader, &mut file)
            .await
            .map_err(|e| Error::Upstream(format!("s3 body stream failed for {key}: {e}")))?;
        file.flush()
            .await
            .map_err(|e| Error::Upstream(format!("flush {}: {e}", path.display())))?;
        Ok(true)
    }

    /// Open an object as a streaming reader: the body is consumed
    /// incrementally, never materialized on local disk. Returns
    /// None when the key is absent. Sequential consumers (JSONL
    /// line streams) use this instead of download_to_file so a
    /// shard's chunks never land in /tmp (2026-12-09: killed
    /// applies leaked 19G of staging and filled the root disk).
    pub async fn download_stream(
        &self,
        key: &str,
    ) -> Result<Option<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>>> {
        let resp = match self
            .retry_transient(|| self.client.get_object().bucket(&self.bucket).key(key).send())
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                let not_found = e
                    .as_service_error()
                    .map(|se| se.is_no_such_key())
                    .unwrap_or(false);
                if not_found {
                    return Ok(None);
                }
                return Err(Error::Upstream(format!("s3 get failed for {key}: {e}")));
            }
        };
        Ok(Some(Box::pin(resp.body.into_async_read())))
    }

    /// Upload a local file via multipart (64 MiB parts), for
    /// artifacts beyond single-PutObject memory/size limits.
    /// Part uploads retry transient dispatch failures; the
    /// multipart upload is aborted on any failure.
    pub async fn put_file_multipart(&self, key: &str, path: &std::path::Path) -> Result<()> {
        use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        const PART_SIZE: u64 = 64 * 1024 * 1024;
        let file_len = tokio::fs::metadata(path)
            .await
            .map_err(|e| Error::Upstream(format!("stat {}: {e}", path.display())))?
            .len();
        if file_len <= PART_SIZE {
            let bytes = tokio::fs::read(path)
                .await
                .map_err(|e| Error::Upstream(format!("read {}: {e}", path.display())))?;
            return self.put(key, bytes).await;
        }
        let create = self
            .retry_transient(|| {
                self.client
                    .create_multipart_upload()
                    .bucket(&self.bucket)
                    .key(key)
                    .send()
            })
            .await
            .map_err(|e| Error::Upstream(format!("s3 multipart create failed for {key}: {e}")))?;
        let upload_id = create
            .upload_id()
            .ok_or_else(|| Error::Upstream(format!("multipart create for {key}: no upload id")))?
            .to_string();
        let abort = |client: Client, bucket: String, key: String, upload_id: String| async move {
            let _ = client
                .abort_multipart_upload()
                .bucket(bucket)
                .key(key)
                .upload_id(upload_id)
                .send()
                .await;
        };
        let mut file = tokio::fs::File::open(path)
            .await
            .map_err(|e| Error::Upstream(format!("open {}: {e}", path.display())))?;
        let mut parts: Vec<CompletedPart> = Vec::new();
        let mut part_number: i32 = 1;
        let mut offset: u64 = 0;
        while offset < file_len {
            let this_part = PART_SIZE.min(file_len - offset);
            let mut buf = vec![0u8; this_part as usize];
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| Error::Upstream(format!("seek {}: {e}", path.display())))?;
            file.read_exact(&mut buf)
                .await
                .map_err(|e| Error::Upstream(format!("read {}: {e}", path.display())))?;
            let uploaded = self
                .retry_transient(|| {
                    self.client
                        .upload_part()
                        .bucket(&self.bucket)
                        .key(key)
                        .upload_id(&upload_id)
                        .part_number(part_number)
                        .body(buf.clone().into())
                        .send()
                })
                .await;
            match uploaded {
                Ok(resp) => {
                    let etag = resp.e_tag().unwrap_or_default().to_string();
                    parts.push(
                        CompletedPart::builder().part_number(part_number).e_tag(etag).build(),
                    );
                }
                Err(e) => {
                    abort(
                        self.client.clone(),
                        self.bucket.clone(),
                        key.to_string(),
                        upload_id.clone(),
                    )
                    .await;
                    return Err(Error::Upstream(format!(
                        "s3 upload_part {part_number} failed for {key}: {e}"
                    )));
                }
            }
            offset += this_part;
            part_number += 1;
        }
        let completed = CompletedMultipartUpload::builder().set_parts(Some(parts)).build();
        let done = self
            .retry_transient(|| {
                self.client
                    .complete_multipart_upload()
                    .bucket(&self.bucket)
                    .key(key)
                    .upload_id(&upload_id)
                    .multipart_upload(completed.clone())
                    .send()
            })
            .await;
        if let Err(e) = done {
            abort(self.client.clone(), self.bucket.clone(), key.to_string(), upload_id).await;
            return Err(Error::Upstream(format!(
                "s3 multipart complete failed for {key}: {e}"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connect_with_endpoint_keeps_accessors_and_defaults_to_aws() {
        // Hermetic: dummy env credentials + IMDS off so config load
        // never touches the network. No live R2/S3 call is made here
        // or anywhere in this test — live verification needs real
        // credentials, which do not exist in this environment.
        std::env::set_var("AWS_ACCESS_KEY_ID", "test");
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "test");
        std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");
        let r2 = S3Source::connect_with_endpoint(
            "vault",
            "auto",
            Some("https://example.r2.cloudflarestorage.com"),
        )
        .await
        .unwrap();
        assert_eq!(r2.bucket(), "vault");
        assert_eq!(r2.region(), "auto");
        assert_eq!(
            r2.endpoint_url(),
            Some("https://example.r2.cloudflarestorage.com")
        );
        let aws = S3Source::connect("vault", "ap-south-1").await.unwrap();
        assert_eq!(aws.bucket(), "vault");
        assert_eq!(aws.endpoint_url(), None);
    }
}
