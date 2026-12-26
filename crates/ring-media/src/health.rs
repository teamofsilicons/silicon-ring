//! `/healthz` (the program runs) and `/readyz` (it can take calls), for whoever starts and stops
//! the copies.

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result};
use axum::{Router, http::StatusCode, routing::get};
use tokio_util::sync::CancellationToken;

/// Whether this worker can take calls.
#[derive(Clone, Default)]
pub struct Health {
    /// Whether ring-server hears it.
    pub connected: Arc<AtomicBool>,
    /// Cancelled on SIGTERM.
    pub draining: CancellationToken,
}

impl Health {
    fn ready(&self) -> (StatusCode, &'static str) {
        if self.draining.is_cancelled() {
            (StatusCode::SERVICE_UNAVAILABLE, "stopping\n")
        } else if !self.connected.load(Ordering::Relaxed) {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "not connected to ring-server\n",
            )
        } else {
            (StatusCode::OK, "ready\n")
        }
    }
}

pub async fn serve(bind: SocketAddr, health: Health) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("cannot listen on {bind}"))?;
    let router = Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .route("/readyz", get(move || async move { health.ready() }));
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, router).await {
            tracing::error!("the health server stopped: {e}");
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_ready_only_while_it_can_take_calls() {
        let health = Health::default();
        assert_eq!(health.ready().0, StatusCode::SERVICE_UNAVAILABLE);
        health.connected.store(true, Ordering::Relaxed);
        assert_eq!(health.ready().0, StatusCode::OK);
        health.draining.cancel();
        assert_eq!(health.ready().0, StatusCode::SERVICE_UNAVAILABLE);
    }
}
