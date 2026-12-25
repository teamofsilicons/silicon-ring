//! Shared clients: HTTP (Deepgram prerecorded) and S3, where audio is stored compressed.

use std::{path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use aws_sdk_s3::{primitives::ByteStream, types::ServerSideEncryption};
use tokio::sync::OnceCell;

use crate::{compress, config::Config};

pub struct Services {
    config: Arc<Config>,
    pub http: reqwest::Client,
    s3: OnceCell<aws_sdk_s3::Client>,
}

const UPLOAD_ATTEMPTS: u32 = 4;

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
                aws_sdk_s3::Client::new(&loader.load().await)
            })
            .await
    }

    fn bucket(&self) -> Result<&str> {
        self.config
            .s3_bucket
            .as_deref()
            .context("RING_S3_BUCKET is not configured")
    }

    /// Uploads a WAV to `key`, compressed when the key says so (`.m4a`; an older ring-server asks
    /// for WAVs). The compressed copy is gone again afterwards; the WAV stays for the caller to
    /// delete. Returns the stored size in bytes.
    pub async fn store(&self, wav: &Path, key: &str) -> Result<u64> {
        if key.ends_with(".wav") {
            self.upload(wav, key, "audio/wav").await?;
            return Ok(std::fs::metadata(wav).map_or(0, |m| m.len()));
        }
        let from = wav.to_owned();
        let compressed = tokio::task::spawn_blocking(move || compress::wav_file(&from))
            .await
            .context("compressing stopped")??;
        let uploaded = self.upload(&compressed, key, compress::MIME).await;
        let bytes = std::fs::metadata(&compressed).map_or(0, |m| m.len());
        let _ = std::fs::remove_file(&compressed);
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
            .map_err(|e| {
                anyhow::anyhow!(
                    "S3 download failed: {}",
                    aws_sdk_s3::error::DisplayErrorContext(&e)
                )
            })?;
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

    /// Uploads a file to `key` in the Ring bucket, encrypted at rest, retrying transient failures.
    pub async fn upload(&self, path: &Path, key: &str, content_type: &str) -> Result<()> {
        let bucket = self.bucket()?;
        let client = self.s3().await;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let body = ByteStream::from_path(path)
                .await
                .with_context(|| format!("cannot read {}", path.display()))?;
            let result = client
                .put_object()
                .bucket(bucket)
                .key(key)
                .content_type(content_type)
                .server_side_encryption(ServerSideEncryption::Aes256)
                .body(body)
                .send()
                .await;
            match result {
                Ok(_) => return Ok(()),
                Err(e) if attempt < UPLOAD_ATTEMPTS => {
                    tracing::warn!(
                        attempt,
                        "S3 upload failed, retrying: {}",
                        aws_sdk_s3::error::DisplayErrorContext(&e)
                    );
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "S3 upload failed: {}",
                        aws_sdk_s3::error::DisplayErrorContext(&e)
                    ));
                }
            }
        }
    }
}
