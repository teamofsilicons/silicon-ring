//! Audio that ring-media kept on its own disk because it could not be stored. Every such file
//! goes to S3 under `kept/`; the originals are only read.

use std::{
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{Context, Result, anyhow, bail};
use aws_sdk_s3::{
    Client,
    error::DisplayErrorContext,
    primitives::ByteStream,
    types::{ChecksumMode, ServerSideEncryption},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};

use crate::source;

/// ring-media makes these again by itself: spoken greetings, and copies made for a conversion.
const MADE_AGAIN: [&str; 2] = ["greetings", "conversions"];
/// The largest file S3 takes in one request. A WAV cannot be larger than 4 GB.
const MAX_BYTES: u64 = 5_000_000_000;

pub async fn copy(dir: &Path, check_only: bool) -> Result<()> {
    let dir = dir
        .canonicalize()
        .with_context(|| format!("cannot open {}", dir.display()))?;
    let bucket =
        setting("RING_S3_BUCKET").context("RING_S3_BUCKET is required with --media-dir")?;
    let prefix = setting("RING_S3_PREFIX").unwrap_or_default();
    let mut files = Vec::new();
    list(&dir, &dir, &mut files)?;
    files.sort();
    println!("{} kept audio files in the folder", files.len());

    let client = client().await;
    let (started, mut bytes, mut copied) = (Instant::now(), 0, 0);
    for name in &files {
        let path = dir.join(name);
        let key = format!(
            "{prefix}kept/{}",
            name.to_str().context("a file name is not UTF-8")?
        );
        let size = fs::metadata(&path)?.len();
        if size > MAX_BYTES {
            bail!("{} is larger than S3 takes in one piece", name.display());
        }
        let sum = source::digest(&path)?;
        let there = stored(&client, &bucket, &key).await?;
        let new = there.is_none();
        if new {
            if check_only {
                bail!("{}: this file is not in S3", name.display());
            }
            upload(&client, &bucket, &key, &path, &sum).await?;
        }
        let there = match there {
            Some(there) => Some(there),
            None => stored(&client, &bucket, &key).await?,
        };
        if there != Some((size, sum)) {
            bail!("{}: S3 has this file with other contents", name.display());
        }
        println!(
            "  {} ({size} bytes): {}, the checksum is the same",
            name.display(),
            if new { "copied" } else { "already in S3" }
        );
        bytes += size;
        copied += u64::from(new);
    }
    println!(
        "Every kept file is in S3 under {prefix}kept/: {} files, {bytes} bytes, {copied} of them new, in {:.1} s",
        files.len(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

/// Every file below `dir`, except what is made again when it is needed.
fn list(root: &Path, dir: &Path, into: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let name = path.strip_prefix(root)?.to_owned();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if dir == root && MADE_AGAIN.iter().any(|skip| Path::new(skip) == name) {
                println!(
                    "  {}/ is left out: ring-media makes these again",
                    name.display()
                );
            } else {
                list(root, &path, into)?;
            }
        } else if kind.is_file() {
            into.push(name);
        } else {
            bail!("{} is neither a file nor a folder", name.display());
        }
    }
    Ok(())
}

async fn upload(
    client: &Client,
    bucket: &str,
    key: &str,
    path: &Path,
    sum: &[u8; 32],
) -> Result<()> {
    // S3 compares the checksum with what arrives, and refuses to replace an object.
    client
        .put_object()
        .bucket(bucket)
        .key(key)
        .content_type(match path.extension().and_then(|e| e.to_str()) {
            Some("wav") => "audio/wav",
            Some("m4a") => "audio/mp4",
            _ => "application/octet-stream",
        })
        .server_side_encryption(ServerSideEncryption::Aes256)
        .checksum_sha256(STANDARD.encode(sum))
        .if_none_match("*")
        .body(ByteStream::from_path(path).await?)
        .send()
        .await
        .map_err(|e| anyhow!("S3 upload failed: {}", DisplayErrorContext(&e)))?;
    Ok(())
}

/// The size and SHA-256 of what S3 has under `key`.
async fn stored(client: &Client, bucket: &str, key: &str) -> Result<Option<(u64, [u8; 32])>> {
    let head = client
        .head_object()
        .bucket(bucket)
        .key(key)
        .checksum_mode(ChecksumMode::Enabled)
        .send()
        .await;
    let head = match head {
        Ok(head) => head,
        Err(e) if e.as_service_error().is_some_and(|e| e.is_not_found()) => return Ok(None),
        Err(e) => return Err(anyhow!("S3 does not answer: {}", DisplayErrorContext(&e))),
    };
    let size = head.content_length().unwrap_or_default().max(0) as u64;
    if let Some(sum) = head
        .checksum_sha256()
        .and_then(|sum| STANDARD.decode(sum).ok())
        .and_then(|sum| sum.try_into().ok())
    {
        return Ok(Some((size, sum)));
    }
    // Stored without that checksum: read it.
    let mut object = client
        .get_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .map_err(|e| anyhow!("S3 download failed: {}", DisplayErrorContext(&e)))?;
    let mut sum = Sha256::new();
    while let Some(part) = object.body.next().await {
        sum.update(part.context("S3 download interrupted")?);
    }
    Ok(Some((size, sum.finalize().into())))
}

async fn client() -> Client {
    let mut config = aws_config::defaults(aws_config::BehaviorVersion::latest());
    if let Some(region) = setting("AWS_REGION") {
        config = config.region(aws_config::Region::new(region));
    }
    let config = config.load().await;
    // Only a test server has an address of its own, and it knows its buckets by path.
    let paths = ["AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"]
        .iter()
        .any(|name| setting(name).is_some());
    Client::from_conf(
        aws_sdk_s3::config::Builder::from(&config)
            .force_path_style(paths)
            .build(),
    )
}

fn setting(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}
