//! What the parts of one running copy share. Whatever other copies must know too is in Postgres.

use std::sync::Arc;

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
}

#[cfg(test)]
pub mod testing {
    use super::*;

    /// A copy of the server on this database, with made-up settings and no other service to reach.
    /// Several on one database are several copies.
    pub async fn app(db: Db) -> AppState {
        with(db, |_| {}).await
    }

    /// `app`, with its settings changed first.
    pub async fn with(db: Db, change: impl FnOnce(&mut Config)) -> AppState {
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
            config,
        })
    }
}
