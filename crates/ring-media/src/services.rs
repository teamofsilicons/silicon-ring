//! Shared clients: HTTP (Deepgram prerecorded) and S3, the only place where anything is kept.

use std::{collections::HashMap, future::Future, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use aws_sdk_s3::{
    error::{DisplayErrorContext, ProvideErrorMetadata},
    primitives::ByteStream,
    types::{ChecksumMode, ServerSideEncryption},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use tokio::{sync::OnceCell, time::Instant};

use crate::{compress, config::Config};

/// How long to try to store audio that exists nowhere else: as long as it takes. When S3 refuses it,
/// because of an outage or of rights we forgot, it waits here until somebody has put that right.
pub const PATIENCE: Duration = Duration::MAX;
/// The longest wait between two tries.
const MAX_DELAY: Duration = Duration::from_secs(20);

pub struct Services {
    config: Arc<Config>,
    pub http: reqwest::Client,
    s3: OnceCell<aws_sdk_s3::Client>,
}

/// An object in the bucket, without its contents.
pub struct Stored {
    pub key: String,
    /// How long ago it was written, when the listing says so.
    pub age: Option<Duration>,
}

/// What the bucket has under one key.
pub struct Object {
    pub bytes: Vec<u8>,
    pub metadata: HashMap<String, String>,
    pub etag: Option<String>,
    pub age: Option<Duration>,
}

/// Repeats `work` until it succeeds, or until it has failed for `patience`.
pub async fn patiently<T, F>(
    patience: Duration,
    what: &str,
    mut work: impl FnMut() -> F,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    let started = Instant::now();
    let mut delay = Duration::from_secs(1);
    loop {
        match work().await {
            Ok(value) => return Ok(value),
            Err(e) if started.elapsed() + delay < patience => {
                tracing::warn!("{what} failed, trying again: {e:#}");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(MAX_DELAY);
            }
            Err(e) => return Err(e),
        }
    }
}

impl Services {
    pub fn new(config: Arc<Config>) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("the HTTP client configuration is static");
        Self {
            config,
            http,
            s3: OnceCell::new(),
        }
    }

    async fn s3(&self) -> &aws_sdk_s3::Client {
        self.s3
            .get_or_init(|| async {
                // The SDK's 3.1 s connect timeout is too eager for a busy uplink; retries cover the rest.
                let timeouts = aws_config::timeout::TimeoutConfig::builder()
                    .connect_timeout(Duration::from_secs(10))
                    .build();
                let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest())
                    .timeout_config(timeouts);
                if let Some(region) = &self.config.aws_region {
                    loader = loader.region(aws_config::Region::new(region.clone()));
                }
                let config = loader.load().await;
                // Only a test server has an address of its own, and it knows its buckets by path.
                let paths = ["AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"]
                    .iter()
                    .any(|name| std::env::var(name).is_ok_and(|url| !url.trim().is_empty()));
                aws_sdk_s3::Client::from_conf(
                    aws_sdk_s3::config::Builder::from(&config)
                        .force_path_style(paths)
                        .build(),
                )
            })
            .await
    }

    pub fn bucket(&self) -> Result<&str> {
        self.config
            .s3_bucket
            .as_deref()
            .context("RING_S3_BUCKET is not configured")
    }

    /// Stores a WAV under `key`, compressed when the key says so (`.m4a`; an older ring-server
    /// asks for WAVs). The compressed copy is gone again afterwards; the WAV stays for the caller
    /// to delete. Returns the stored size in bytes.
    pub async fn store(&self, wav: &Path, key: &str) -> Result<u64> {
        // Nothing would help against a missing setting.
        self.bucket()?;
        let wanted = !key.ends_with(".wav");
        let (from, mime) = if wanted {
            let from = wav.to_owned();
            let compressed = tokio::task::spawn_blocking(move || compress::wav_file(&from))
                .await
                .context("compressing stopped")??;
            (compressed, compress::MIME)
        } else {
            (wav.to_owned(), "audio/wav")
        };
        let bytes = std::fs::metadata(&from).map_or(0, |m| m.len());
        let uploaded = patiently(PATIENCE, "storing audio", || self.upload(&from, key, mime)).await;
        if wanted {
            let _ = std::fs::remove_file(&from);
        }
        uploaded.map(|()| bytes)
    }

    /// Downloads `key` into `path`.
    pub async fn download(&self, key: &str, path: &Path) -> Result<()> {
        let object = self
            .s3()
            .await
            .get_object()
            .bucket(self.bucket()?)
            .key(key)
            .send()
            .await
            .map_err(|e| anyhow!("S3 download failed: {}", DisplayErrorContext(&e)))?;
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let mut body = object.body.into_async_read();
        let mut file = tokio::fs::File::create(path).await?;
        tokio::io::copy(&mut body, &mut file)
            .await
            .context("S3 download interrupted")?;
        tokio::io::AsyncWriteExt::flush(&mut file).await?;
        Ok(())
    }

    /// Uploads a file to `key` in the Ring bucket, encrypted at rest.
    pub async fn upload(&self, path: &Path, key: &str, content_type: &str) -> Result<()> {
        let body = ByteStream::from_path(path)
            .await
            .with_context(|| format!("cannot read {}", path.display()))?;
        self.s3()
            .await
            .put_object()
            .bucket(self.bucket()?)
            .key(key)
            .content_type(content_type)
            .server_side_encryption(ServerSideEncryption::Aes256)
            .body(body)
            .send()
            .await
            .map_err(|e| anyhow!("S3 upload failed: {}", DisplayErrorContext(&e)))?;
        Ok(())
    }

    /// Stores a small object.
    pub async fn put(&self, key: &str, bytes: Vec<u8>, content_type: &str) -> Result<()> {
        self.s3()
            .await
            .put_object()
            .bucket(self.bucket()?)
            .key(key)
            .content_type(content_type)
            .server_side_encryption(ServerSideEncryption::Aes256)
            .checksum_sha256(STANDARD.encode(Sha256::digest(&bytes)))
            .body(bytes.into())
            .send()
            .await
            .map_err(|e| anyhow!("S3 upload failed: {}", DisplayErrorContext(&e)))?;
        Ok(())
    }

    /// Stores `bytes` in place of the object that had `etag`, or where there was none, and makes
    /// sure S3 has them. Returns false when somebody else wrote there meanwhile.
    pub async fn replace(
        &self,
        key: &str,
        bytes: Vec<u8>,
        content_type: &str,
        metadata: HashMap<String, String>,
        etag: Option<String>,
    ) -> Result<bool> {
        let sum = STANDARD.encode(Sha256::digest(&bytes));
        let size = bytes.len() as i64;
        let (client, bucket) = (self.s3().await, self.bucket()?);
        let put = client
            .put_object()
            .bucket(bucket)
            .key(key)
            .content_type(content_type)
            .server_side_encryption(ServerSideEncryption::Aes256)
            .checksum_sha256(&sum)
            .set_metadata(Some(metadata))
            .set_if_none_match(etag.is_none().then(|| "*".into()))
            .set_if_match(etag)
            .body(bytes.into())
            .send()
            .await;
        if let Err(e) = put {
            // Both answers mean that another write came first.
            if matches!(
                e.code(),
                Some("PreconditionFailed" | "ConditionalRequestConflict")
            ) {
                return Ok(false);
            }
            return Err(anyhow!("S3 upload failed: {}", DisplayErrorContext(&e)));
        }
        let head = client
            .head_object()
            .bucket(bucket)
            .key(key)
            .checksum_mode(ChecksumMode::Enabled)
            .send()
            .await
            .map_err(|e| anyhow!("S3 does not answer: {}", DisplayErrorContext(&e)))?;
        if head.content_length() != Some(size) || head.checksum_sha256() != Some(sum.as_str()) {
            bail!("S3 does not have the file as it was sent");
        }
        Ok(true)
    }

    /// Reads a small object, or None when there is none.
    pub async fn get(&self, key: &str) -> Result<Option<Object>> {
        let object = self
            .s3()
            .await
            .get_object()
            .bucket(self.bucket()?)
            .key(key)
            .send()
            .await;
        let object = match object {
            Ok(object) => object,
            Err(e) if e.as_service_error().is_some_and(|e| e.is_no_such_key()) => return Ok(None),
            Err(e) => return Err(anyhow!("S3 download failed: {}", DisplayErrorContext(&e))),
        };
        Ok(Some(Object {
            metadata: object.metadata.unwrap_or_default(),
            etag: object.e_tag,
            age: age(object.last_modified),
            bytes: object
                .body
                .collect()
                .await
                .context("S3 download interrupted")?
                .to_vec(),
        }))
    }

    /// Every object whose key starts with `prefix`, in the order of their keys.
    pub async fn list(&self, prefix: &str) -> Result<Vec<Stored>> {
        let mut pages = self
            .s3()
            .await
            .list_objects_v2()
            .bucket(self.bucket()?)
            .prefix(prefix)
            .into_paginator()
            .send();
        let mut stored = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|e| anyhow!("S3 list failed: {}", DisplayErrorContext(&e)))?;
            stored.extend(
                page.contents
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|object| {
                        Some(Stored {
                            key: object.key?,
                            age: age(object.last_modified),
                        })
                    }),
            );
        }
        Ok(stored)
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        self.s3()
            .await
            .delete_object()
            .bucket(self.bucket()?)
            .key(key)
            .send()
            .await
            .map_err(|e| anyhow!("S3 delete failed: {}", DisplayErrorContext(&e)))?;
        Ok(())
    }
}

fn age(at: Option<aws_sdk_s3::primitives::DateTime>) -> Option<Duration> {
    let at = std::time::SystemTime::try_from(at?).ok()?;
    Some(at.elapsed().unwrap_or_default())
}
