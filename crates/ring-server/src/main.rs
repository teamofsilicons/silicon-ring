//! ring-server: the Silicon Ring control plane.

mod accounts;
mod app;
mod blocks;
mod calls;
mod cleanup;
mod config;
mod copies;
mod db;
mod deletion;
mod error;
mod events;
mod extract;
mod hooks;
mod idempotency;
mod interface;
mod leases;
mod livekit;
mod media;
mod push;
mod ratelimit;
mod realtime;
mod recordings;
mod router;
mod s3;
mod sessions;
mod settings;
#[cfg(test)]
mod sign_out_tests;
#[cfg(test)]
mod tests;
mod timers;
mod ting;
mod transcript;
mod util;
mod voicemail;
mod webhook;
mod webpush;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing_subscriber::EnvFilter;

use crate::app::{App, AppState};
use crate::config::{Config, ConfigError};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "ring-server: the Silicon Ring control plane

Usage: ring-server [serve | migrate | --version | --help]

  serve     Answers requests (the default). It never changes the database's tables.
  migrate   Brings the database up to this version, then ends. Run it before `serve`.

Settings come from the environment; .env.example in the repository lists them all. `migrate` needs
only DATABASE_URL and SILICON_ACCOUNTS_BACKEND_URL.";

/// How long this copy goes on taking requests after it was told to stop, until nobody sends it any.
const DRAIN: Duration = Duration::from_secs(5);
/// How long each of the next steps may take: the sockets, the requests, the work after them, and the
/// goodbye. Everything together stays below 25 seconds.
const CLOSE_SOCKETS: Duration = Duration::from_secs(2);
const FINISH_REQUESTS: Duration = Duration::from_secs(8);
const FINISH_TASKS: Duration = Duration::from_secs(5);
const LEAVE: Duration = Duration::from_secs(2);

type Outcome = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn main() {
    let command = std::env::args().nth(1).unwrap_or_else(|| "serve".into());
    let result = match command.as_str() {
        "serve" => start(|| Ok(serve(Config::from_env()?))),
        "migrate" => start(|| Ok(migrate(config::database_url()?, config::accounts_url()?))),
        "--version" | "-V" => {
            println!("ring-server {VERSION}");
            return;
        }
        "--help" | "-h" => {
            println!("{USAGE}");
            return;
        }
        other => {
            eprintln!("ring-server: unknown argument {other:?}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    if let Err(error) = result {
        tracing::error!(%error, "ring-server ended");
        std::process::exit(1);
    }
}

/// Sets up logs and threads, and runs what `prepare` makes of the settings.
fn start<F: Future<Output = Outcome>>(prepare: impl FnOnce() -> Result<F, ConfigError>) -> Outcome {
    let settings = || {
        let threads = config::worker_threads()?;
        log(config::readable_logs()?);
        Ok::<_, ConfigError>((threads, prepare()?))
    };
    let (threads, run) = settings().unwrap_or_else(|error| {
        eprintln!("ring-server: {error}");
        std::process::exit(2);
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()?;
    runtime.block_on(run)
}

/// Logs to stdout, a line of JSON each.
fn log(readable: bool) {
    // aws-config logs the loaded credentials (access key id included) at info; keep that out.
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"))
        .add_directive("aws_config=warn".parse().expect("static directive"));
    let logs = tracing_subscriber::fmt().with_env_filter(filter);
    if readable {
        logs.init();
    } else {
        logs.json().flatten_event(true).init();
    }
}

async fn migrate(database_url: String, accounts_url: String) -> Outcome {
    let db = db::Db::new(&database_url, 2)?;
    db.migrate().await?;
    let mut conn = db.conn().await?;
    sessions::bind_to_accounts(&mut conn, &accounts_url).await?;
    tracing::info!(version = VERSION, "the database is up to date");
    Ok(())
}

async fn new_app(config: Config) -> Result<AppState, Box<dyn std::error::Error + Send + Sync>> {
    let s3 = match &config.s3_bucket {
        Some(bucket) => Some(s3::S3::new(bucket, &config.aws_region).await),
        None => None,
    };
    Ok(Arc::new(App {
        copy_id: util::new_id("copy_"),
        db: db::Db::new(&config.database_url, config.database_connections)?,
        sealer: util::Sealer::new(&config.encryption_key),
        accounts: accounts::Accounts::new(&config)?,
        hub: realtime::Hub::default(),
        media: media::MediaLinks::default(),
        livekit: livekit::LiveKit::new(&config),
        push: push::Push::new(&config).map_err(|e| format!("push configuration: {e}"))?,
        ting: ting::Ting::new(&config.ting_url),
        s3,
        conversions: recordings::Conversions::default(),
        timers: timers::Timers::default(),
        interfaces: interface::InterfaceTokens::default(),
        stopping: CancellationToken::new(),
        stopping_done: CancellationToken::new(),
        tasks: TaskTracker::new(),
        health: app::HealthMetrics::new(),
        config,
    }))
}

async fn serve(config: Config) -> Outcome {
    let app = new_app(config).await?;
    tracing::info!(
        version = VERSION,
        copy_id = app.copy_id,
        push = app.push.summary(),
        s3 = app.s3.is_some(),
        accounts_webhook = app.config.accounts_webhook_secret.is_some(),
        "starting ring-server"
    );
    let public = TcpListener::bind(app.config.bind).await?;
    let internal = TcpListener::bind(app.config.internal_bind).await?;
    tracing::info!(bind = %app.config.bind, internal_bind = %app.config.internal_bind, "listening");

    tokio::spawn(events::listen(app.clone()));
    tokio::spawn(copies::worker(app.clone()));
    let work = [
        tokio::spawn(timers::worker(app.clone())),
        tokio::spawn(ting::worker(app.clone())),
    ];

    // Cancelled when no new connections are taken any more.
    let closed = CancellationToken::new();
    let public = axum::serve(
        public,
        router::build(app.clone()).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(closed.clone().cancelled_owned());
    let internal = axum::serve(internal, router::internal(app.clone()))
        .with_graceful_shutdown(closed.clone().cancelled_owned());
    let mut servers = tokio::spawn(async move { tokio::try_join!(public, internal) });

    tokio::select! {
        ended = &mut servers => {
            ended??;
            return Err("the server stopped listening".into());
        }
        _ = shutdown() => {}
    }
    stop(&app, closed, servers, work).await;
    Ok(())
}

/// Hands this copy's work to the others: no new work, then the end of what runs.
async fn stop(
    app: &AppState,
    closed: CancellationToken,
    servers: tokio::task::JoinHandle<std::io::Result<((), ())>>,
    work: [tokio::task::JoinHandle<()>; 2],
) {
    tracing::info!("stopping");
    // `/readyz` says 503 from now on, and ring-media connects to another copy.
    app.stopping.cancel();
    tokio::time::sleep(DRAIN).await;
    app.hub.shut_down(CLOSE_SOCKETS).await;
    closed.cancel();
    if tokio::time::timeout(FINISH_REQUESTS, servers)
        .await
        .is_err()
    {
        tracing::warn!("some requests did not end in time");
    }
    app.tasks.close();
    let finished = async {
        for worker in work {
            let _ = worker.await;
        }
        app.tasks.wait().await;
    };
    if tokio::time::timeout(FINISH_TASKS, finished).await.is_err() {
        // Timed work is done again by another copy.
        tracing::warn!("some work did not end in time");
    }
    match tokio::time::timeout(LEAVE, copies::leave(app)).await {
        Ok(Ok(())) => {}
        // The others notice after a few seconds.
        _ => tracing::warn!("could not say that this copy stops"),
    }
    app.stopping_done.cancel();
    tracing::info!("stopped");
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
