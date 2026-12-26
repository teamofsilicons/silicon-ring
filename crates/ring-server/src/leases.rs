//! Work only one copy may do at a time, and that waits for something outside (Accounts, Ting), so no
//! transaction may stay open for it. The holder says every few seconds that it is still there; when
//! it stops doing so, another copy gets the lease.

use std::time::Duration;

use tokio::task::AbortHandle;

use crate::db::{Db, Result, exec};
use crate::util::new_id;

const LEASE_MS: i64 = 45_000;
const RENEW_EVERY: Duration = Duration::from_secs(10);

/// Held until `release`, or until dropped, which releases it a moment later.
pub struct Lease {
    db: Db,
    name: String,
    holder: String,
    renewing: AbortHandle,
    released: bool,
}

/// The lease `name`, unless somebody has it.
pub async fn try_take(db: &Db, name: &str) -> Result<Option<Lease>> {
    let holder = new_id("lease_");
    let taken = {
        let mut conn = db.conn().await?;
        exec!(
            conn,
            "INSERT INTO leases (name, holder, until) VALUES ($1, $2, ring_now() + $3)
             ON CONFLICT (name) DO UPDATE SET holder = excluded.holder, until = excluded.until WHERE leases.until <= ring_now()",
            name,
            &holder,
            LEASE_MS
        )?
    };
    if taken == 0 {
        return Ok(None);
    }
    let renewing = tokio::spawn(renew(db.clone(), name.to_string(), holder.clone())).abort_handle();
    Ok(Some(Lease {
        db: db.clone(),
        name: name.to_string(),
        holder,
        renewing,
        released: false,
    }))
}

/// Waits for the lease `name`, at most `wait`; `None` when somebody had it all that time.
pub async fn take(db: &Db, name: &str, wait: Duration) -> Result<Option<Lease>> {
    let until = tokio::time::Instant::now() + wait;
    let mut pause = Duration::from_millis(25);
    loop {
        if let Some(lease) = try_take(db, name).await? {
            return Ok(Some(lease));
        }
        if tokio::time::Instant::now() + pause > until {
            return Ok(None);
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_millis(400));
    }
}

async fn renew(db: Db, name: String, holder: String) {
    loop {
        tokio::time::sleep(RENEW_EVERY).await;
        let renewed = async {
            let mut conn = db.conn().await?;
            exec!(
                conn,
                "UPDATE leases SET until = ring_now() + $3 WHERE name = $1 AND holder = $2",
                &name,
                &holder,
                LEASE_MS
            )
        };
        if let Err(error) = renewed.await {
            tracing::warn!(%error, name, "could not renew a lease");
        }
    }
}

async fn give_back(db: Db, name: String, holder: String) {
    let given = async {
        let mut conn = db.conn().await?;
        exec!(
            conn,
            "DELETE FROM leases WHERE name = $1 AND holder = $2",
            &name,
            &holder
        )
    };
    if let Err(error) = given.await {
        tracing::warn!(%error, name, "could not give back a lease; it runs out by itself");
    }
}

impl Lease {
    pub async fn release(mut self) {
        self.renewing.abort();
        self.released = true;
        give_back(
            self.db.clone(),
            std::mem::take(&mut self.name),
            std::mem::take(&mut self.holder),
        )
        .await;
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.renewing.abort();
        if !self.released
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(give_back(
                self.db.clone(),
                std::mem::take(&mut self.name),
                std::mem::take(&mut self.holder),
            ));
        }
    }
}
