//! ring-media: Silicon Ring's media worker. It runs the server-side LiveKit participants
//! (silicon representatives, the call recorder with live speech-to-text, and the voicemail
//! player) on behalf of ring-server, which directs it over a WebSocket.

mod archive;
mod audio;
mod codec;
mod compress;
mod config;
mod gate;
mod health;
mod link;
mod live;
mod peer;
mod pieces;
mod preroll;
mod recorder;
mod representative;
mod room;
mod roster;
mod services;
mod sight;
mod stt;
mod supervisor;
mod voicemail;

use std::{process::ExitCode, sync::Arc, time::Duration};

use ring_proto::internal::FromMedia;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use crate::{config::Config, health::Health, link::Reporter, supervisor::Supervisor};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long sessions have to store what they hold and leave, once their calls took too long to end.
const LEAVE_TIMEOUT: Duration = Duration::from_secs(240);
/// How long ring-server has to hear that this worker is stopping before that stops mattering.
const TOLD_TIMEOUT: Duration = Duration::from_secs(10);

const HELP: &str = "\
ring-media: Silicon Ring media worker (representatives, recorder, voicemail, speech-to-text)

Usage: ring-media [--version | --help]

Connects to ring-server's internal media socket and runs the LiveKit participants it asks for.
On SIGTERM it takes no new calls and ends once the ones it has are over.

Environment:
  RING_MEDIA_SERVER_URL   ring-server's internal socket, e.g. ws://127.0.0.1:8765/internal/media
  RING_MEDIA_SECRET       shared secret for that socket
  RING_LIVEKIT_URL        LiveKit URL (http(s):// or ws(s)://), default ws://127.0.0.1:7880
  OPENAI_API_KEY          GPT-Live, for representatives and Natural Voice synthesis
  RING_GPT_LIVE_MODEL     GPT-Live model, default gpt-live-1.2; with gpt-live-1.1 or gpt-live-1
                          silicons hear calls but don't see video
  RING_DELEGATION_MODEL   the OpenAI model representatives delegate to, default gpt-6.1-terra;
                          client sends every delegation straight to the silicon
  DEEPGRAM_API_KEY        speech-to-text
  RING_S3_BUCKET          bucket for recordings, voicemail and greetings
  RING_S3_PREFIX          what the greetings' keys begin with, e.g. production/
  AWS_REGION              region of that bucket
  RING_MEDIA_SCRATCH_DIR  files of a single task, default ring-media in the temporary folder
  RING_MEDIA_HEALTH_BIND  where /healthz and /readyz answer, default 0.0.0.0:8080
  RING_MEDIA_DRAIN_SECONDS  how long calls may go on after SIGTERM, default 17700; five minutes
                          less than the pod's own limit, to store what is left
  RUST_LOG                log filter, default info
";

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("-V" | "--version") => {
            println!("ring-media {VERSION}");
            return ExitCode::SUCCESS;
        }
        Some("-h" | "--help") => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Some(other) => {
            eprintln!("ring-media: unexpected argument {other:?}\n\n{HELP}");
            return ExitCode::from(2);
        }
        None => {}
    }
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    // The AWS SDK logs credential details at info.
    let filter = filter.add_directive("aws_config=warn".parse().expect("static directive"));
    tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_env_filter(filter)
        .init();
    // Several TLS stacks are linked (LiveKit, AWS, reqwest); pick one provider for all of them.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("ring-media: cannot start the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> anyhow::Result<()> {
    let config = Arc::new(Config::from_env()?);
    config.warn_missing();
    tracing::info!(
        version = VERSION,
        livekit = %config.livekit_url,
        gpt_live = live::model(),
        "ring-media starting"
    );

    let (reporter, outgoing) = Reporter::channel();
    let health = Health::default();
    health::serve(config.health_bind, health.clone()).await?;
    let supervisor = Arc::new(Supervisor::new(
        config.clone(),
        reporter,
        health.draining.clone(),
    ));
    tracing::info!(worker_id = %supervisor.worker_id, "this worker");
    tokio::spawn(voicemail::sweep_greetings(supervisor.clone()));
    let (told, link_stop) = (CancellationToken::new(), CancellationToken::new());
    let link = tokio::spawn(link::run(
        config.clone(),
        supervisor.clone(),
        outgoing,
        health.connected.clone(),
        told.clone(),
        link_stop.clone(),
    ));

    terminated().await;
    tracing::info!(
        calls = supervisor.active_rings().len(),
        "stopping: no new calls, and the ones here go on until they end"
    );
    supervisor.draining.cancel();
    supervisor.reporter.send(FromMedia::Draining);
    supervisor.tracker.close();
    let over = async {
        // A call given to this worker before ring-server heard of the signal has arrived by then.
        let _ = tokio::time::timeout(TOLD_TIMEOUT, told.cancelled()).await;
        supervisor.tracker.wait().await;
    };
    tokio::select! {
        _ = over => {}
        _ = tokio::time::sleep(config.drain) => {
            tracing::warn!("calls did not end in time; leaving them to another worker");
            supervisor.shutdown.cancel();
            if tokio::time::timeout(LEAVE_TIMEOUT, supervisor.tracker.wait()).await.is_err() {
                tracing::error!("sessions did not finish in time");
            }
        }
        _ = terminated() => tracing::warn!("second signal: exiting now"),
    }
    link_stop.cancel();
    if tokio::time::timeout(Duration::from_secs(20), link)
        .await
        .is_err()
    {
        tracing::warn!("could not deliver the last results to ring-server");
    }
    tracing::info!("stopped");
    Ok(())
}

async fn terminated() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
