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
