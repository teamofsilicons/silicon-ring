//! What the parts of one running copy share. Whatever other copies must know too is in Postgres.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use serde_json::{Value, json};

use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::accounts::Accounts;
use crate::config::Config;
use crate::db::Db;
use crate::interface::InterfaceTokens;
use crate::livekit::LiveKit;
use crate::media::MediaLinks;
use crate::push::Push;
use crate::realtime::Hub;
use crate::s3::S3;
use crate::timers::Timers;
use crate::ting::Ting;
use crate::util::Sealer;

pub type AppState = Arc<App>;

pub struct App {
    pub config: Config,
    /// This process, for as long as it runs.
    pub copy_id: String,
    pub db: Db,
    pub sealer: Sealer,
    pub accounts: Accounts,
    pub hub: Hub,
    pub media: MediaLinks,
    pub livekit: LiveKit,
    pub push: Push,
    pub ting: Ting,
    pub s3: Option<S3>,
    pub conversions: crate::recordings::Conversions,
    pub timers: Timers,
    pub interfaces: InterfaceTokens,
    /// Cancelled when the server is told to stop: no new sockets and no new timed work.
    pub stopping: CancellationToken,
    /// Cancelled once the last request is answered.
    pub stopping_done: CancellationToken,
    /// Work that goes on after its request was answered (pushes, revoking a sign-in). A copy that
    /// stops waits for it.
    pub tasks: TaskTracker,
    /// Process-local request counters exposed by the unauthenticated `/health` endpoint.
    pub health: HealthMetrics,
}

pub struct HealthMetrics {
    started: Instant,
    requests_total: AtomicU64,
    requests_by_endpoint: Mutex<HashMap<String, u64>>,
}

impl HealthMetrics {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            requests_total: AtomicU64::new(0),
            requests_by_endpoint: Mutex::new(HashMap::new()),
        }
    }

    pub fn record(&self, endpoint: &str) {
        self.requests_total.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut counts) = self.requests_by_endpoint.lock() {
            *counts.entry(endpoint.to_owned()).or_default() += 1;
        }
    }

    pub fn snapshot(&self) -> Value {
        let memory_used = proc_kb("VmRSS");
        let memory_total = proc_kb_from("/proc/meminfo", "MemTotal");
        let (storage_used, storage_total) = std::process::Command::new("df")
            .args(["-Pk", "."])
            .output()
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .and_then(|text| text.lines().last().map(str::to_owned))
            .and_then(|line| {
                let fields: Vec<_> = line.split_whitespace().collect();
                Some((
                    fields.get(2)?.parse::<u64>().ok()? * 1024,
                    fields.get(1)?.parse::<u64>().ok()? * 1024,
                ))
            })
            .map(|(used, total)| (Some(used), Some(total)))
            .unwrap_or((None, None));
        let requests_by_endpoint = self
            .requests_by_endpoint
            .lock()
            .map(|counts| counts.clone())
            .unwrap_or_default();
        json!({
            "status": "ok",
            "service": "silicon-ring",
            "uptime_seconds": self.started.elapsed().as_secs(),
            "memory": { "used_bytes": memory_used.map(|value| value * 1024), "total_bytes": memory_total.map(|value| value * 1024) },
            "storage": { "used_bytes": storage_used, "total_bytes": storage_total },
            "requests_total": self.requests_total.load(Ordering::Relaxed),
            "requests_by_endpoint": requests_by_endpoint,
            "process": { "pid": std::process::id() },
        })
    }
}

impl Default for HealthMetrics {
    fn default() -> Self {
        Self::new()
    }
}

fn proc_kb(key: &str) -> Option<u64> {
    proc_kb_from("/proc/self/status", key)
}

fn proc_kb_from(path: &str, key: &str) -> Option<u64> {
    std::fs::read_to_string(path)
        .ok()?
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            (name == key)
                .then(|| value.split_whitespace().next()?.parse::<u64>().ok())
                .flatten()
        })
}

#[cfg(test)]
pub mod testing {
    use super::*;

    /// A copy of the server on this database, with made-up settings and no other service to reach.
    /// Several on one database are several copies.
    pub fn app(db: Db) -> AppState {
        with(db, |_| {})
    }

    /// `app`, with its settings changed first.
    pub fn with(db: Db, change: impl FnOnce(&mut Config)) -> AppState {
        let mut config = Config::for_tests();
        change(&mut config);
        Arc::new(App {
            copy_id: crate::util::new_id("copy_"),
            db,
            sealer: Sealer::new(&config.encryption_key),
            accounts: Accounts::new(&config).expect("Accounts"),
            hub: Hub::default(),
            media: MediaLinks::default(),
            livekit: LiveKit::new(&config),
            push: Push::new(&config).expect("push"),
            ting: Ting::new(&config.ting_url),
            s3: None,
            conversions: Default::default(),
            timers: Timers::default(),
            interfaces: InterfaceTokens::default(),
            stopping: CancellationToken::new(),
            stopping_done: CancellationToken::new(),
            tasks: TaskTracker::new(),
            health: HealthMetrics::new(),
            config,
        })
    }
}
