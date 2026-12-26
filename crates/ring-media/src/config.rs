use std::{net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail};

/// The OpenAI model a representative delegates to unless `RING_DELEGATION_MODEL` says otherwise.
const DEFAULT_DELEGATION_MODEL: &str = "gpt-6.1-terra";
/// How long calls may go on after SIGTERM: five hours, less five minutes to store what is left
/// before a pod is ended for good.
const DEFAULT_DRAIN_SECONDS: u64 = 5 * 3600 - 300;

/// Runtime configuration, read once from the environment.
#[derive(Clone)]
pub struct Config {
    /// ring-server's internal media WebSocket (`/internal/media`).
    pub server_url: String,
    pub media_secret: String,
    /// LiveKit signalling URL as a `ws://` or `wss://` URL.
    pub livekit_url: String,
    pub openai_key: Option<String>,
    pub deepgram_key: Option<String>,
    /// The OpenAI model a representative's GPT-Live session delegates to (Responses delegation,
    /// which asks the silicon through `ask_silicon` when it needs to), or None to send every
    /// delegation straight to the silicon (`RING_DELEGATION_MODEL=client`).
    pub delegation_model: Option<String>,
    pub s3_bucket: Option<String>,
    /// What every key this service makes up itself begins with, e.g. `production/`.
    pub s3_prefix: String,
    pub aws_region: Option<String>,
    /// Scratch files of a single task. Nothing in it is needed after a restart.
    pub scratch_dir: PathBuf,
    /// Where `/healthz` and `/readyz` answer.
    pub health_bind: SocketAddr,
    /// How long calls may go on after SIGTERM.
    pub drain: Duration,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let server_url = required("RING_MEDIA_SERVER_URL")?;
        if !(server_url.starts_with("ws://") || server_url.starts_with("wss://")) {
            bail!("RING_MEDIA_SERVER_URL must be a ws:// or wss:// URL");
        }
        let livekit_url = websocket_url(
            &optional("RING_LIVEKIT_URL").unwrap_or_else(|| "ws://127.0.0.1:7880".into()),
        )?;
        let scratch_dir = optional("RING_MEDIA_SCRATCH_DIR")
            .map_or_else(|| std::env::temp_dir().join("ring-media"), PathBuf::from);
        std::fs::create_dir_all(&scratch_dir).with_context(|| {
            format!("cannot create the scratch folder {}", scratch_dir.display())
        })?;
        let health_bind = optional("RING_MEDIA_HEALTH_BIND")
            .unwrap_or_else(|| "0.0.0.0:8080".into())
            .parse()
            .context("RING_MEDIA_HEALTH_BIND must be an address and a port")?;
        let drain = match optional("RING_MEDIA_DRAIN_SECONDS") {
            Some(seconds) => seconds
                .parse()
                .context("RING_MEDIA_DRAIN_SECONDS must be a number")?,
            None => DEFAULT_DRAIN_SECONDS,
        };
        Ok(Self {
            server_url,
            media_secret: required("RING_MEDIA_SECRET")?,
            livekit_url,
            openai_key: optional("OPENAI_API_KEY"),
            deepgram_key: optional("DEEPGRAM_API_KEY"),
            delegation_model: match optional("RING_DELEGATION_MODEL") {
                Some(model) if model == "client" => None,
                model => Some(model.unwrap_or_else(|| DEFAULT_DELEGATION_MODEL.into())),
            },
            s3_bucket: optional("RING_S3_BUCKET"),
            s3_prefix: optional("RING_S3_PREFIX").unwrap_or_default(),
            aws_region: optional("AWS_REGION"),
            scratch_dir,
            health_bind,
            drain: Duration::from_secs(drain),
        })
    }

    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self {
            server_url: "ws://127.0.0.1:1/internal/media".into(),
            media_secret: "test".into(),
            livekit_url: "ws://127.0.0.1:1".into(),
            openai_key: None,
            deepgram_key: None,
            delegation_model: None,
            s3_bucket: Some("ring-test".into()),
            s3_prefix: "test/".into(),
            aws_region: Some("us-east-1".into()),
            scratch_dir: std::env::temp_dir(),
            health_bind: ([127, 0, 0, 1], 0).into(),
            drain: Duration::ZERO,
        }
    }

    pub fn openai_key(&self) -> Result<&str> {
        self.openai_key
            .as_deref()
            .context("OPENAI_API_KEY is not configured")
    }

    pub fn deepgram_key(&self) -> Result<&str> {
        self.deepgram_key
            .as_deref()
            .context("DEEPGRAM_API_KEY is not configured")
    }

    /// Log which optional integrations are missing; values are never logged.
    pub fn warn_missing(&self) {
        for (name, present) in [
            ("OPENAI_API_KEY", self.openai_key.is_some()),
            ("DEEPGRAM_API_KEY", self.deepgram_key.is_some()),
            ("RING_S3_BUCKET", self.s3_bucket.is_some()),
            ("AWS_REGION", self.aws_region.is_some()),
        ] {
            if !present {
                tracing::warn!("{name} is not set; work that needs it will be reported as failed");
            }
        }
    }
}

fn required(name: &str) -> Result<String> {
    optional(name).with_context(|| format!("{name} is required"))
}

fn optional(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// LiveKit's SDK wants a WebSocket URL; deployments often configure the HTTP origin instead.
fn websocket_url(url: &str) -> Result<String> {
    let url = url.trim_end_matches('/');
    if let Some(rest) = url.strip_prefix("http://") {
        Ok(format!("ws://{rest}"))
    } else if let Some(rest) = url.strip_prefix("https://") {
        Ok(format!("wss://{rest}"))
    } else if url.starts_with("ws://") || url.starts_with("wss://") {
        Ok(url.to_owned())
    } else {
        bail!("RING_LIVEKIT_URL must be an http(s):// or ws(s):// URL")
    }
}
