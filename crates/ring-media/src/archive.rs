//! Stored audio in its other form: recordings from before Ring compressed them become small, and
//! a player that knows no Opus gets a WAV to play.

use std::{path::Path, sync::Arc};

use anyhow::{Context, Result, bail};
use ring_proto::internal::FromMedia;

use crate::{compress, recorder::file_name, supervisor::Supervisor};

/// One at a time: an hour of audio is hundreds of megabytes as a WAV, and calls come first.
static CONVERTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn convert(supervisor: Arc<Supervisor>, from_key: String, to_key: String) {
    let _converting = CONVERTING.lock().await;
    let dir = supervisor
        .config
        .data_dir
        .join("conversions")
        .join(file_name(&to_key));
    let result = run(&supervisor, &dir, &from_key, &to_key).await;
    let _ = std::fs::remove_dir_all(&dir);
    let error = result.err().map(|e| {
        tracing::warn!(from_key, to_key, "stored audio not converted: {e:#}");
        format!("{e:#}")
    });
    supervisor
        .reporter
        .send(FromMedia::AudioConverted { to_key, error });
}

async fn run(supervisor: &Supervisor, dir: &Path, from_key: &str, to_key: &str) -> Result<()> {
    let services = &supervisor.services;
    let (wav, compressed) = (dir.join("audio.wav"), dir.join("stored.m4a"));
    if to_key.ends_with(".wav") {
        services.download(from_key, &compressed).await?;
        let to = wav.clone();
        blocking(move || compress::to_wav(&compressed, &to)).await?;
        return services.upload(&wav, to_key, "audio/wav").await;
    }
    services.download(from_key, &wav).await?;
    let (from, copy) = (wav.clone(), dir.join("check.wav"));
    // The WAV will be deleted, so the copy has to play back to its full length first.
    let made = blocking(move || {
        let made = compress::wav_file(&from)?;
        let bytes = std::fs::metadata(&from)?.len().saturating_sub(44);
        compress::to_wav(&made, &copy)?;
        let played = std::fs::metadata(&copy)?.len().saturating_sub(44);
        // Synthesised voicemail comes back at twice its rate.
        if played != bytes && played != bytes * 2 {
            bail!("the compressed copy holds {played} bytes of audio, not {bytes}");
        }
        std::fs::remove_file(&copy)?;
        Ok(made)
    })
    .await?;
    services.upload(&made, to_key, compress::MIME).await
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .context("converting stopped")?
}
