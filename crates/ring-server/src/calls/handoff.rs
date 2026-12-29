//! Moving a call between one person's devices, whichever app is on them.
//!
//! A device takes a call with `POST /v1/calls/{ringid}/media` (`engine::media`). This is the other
//! direction: a device offers the call to another, which then takes it the same way. An offer moves
//! nothing by itself; the call stays where it is until the other device takes it. Offers are rows, so
//! the other device may be connected to another copy of this server.

use std::time::Duration;

use axum::http::StatusCode;
use ring_proto::{
    Call, CallState, Event, HANDOFF_OFFER_SECONDS, HandoffOffer, OfferedHandoff, codes,
};

use super::{device_ref, engine, render};
use crate::app::AppState;
use crate::db::{Conn, Result, exec, maybe, values};
use crate::error::{ApiError, ApiResult};
use crate::extract::Auth;
use crate::util::{now_ms, time};
use crate::{copies, events, ratelimit, sessions};

// ---- offers standing right now, one per person and call ----------------------------------------

async fn put(conn: &mut Conn, uuid: &str, offer: &HandoffOffer) -> Result<()> {
    exec!(
        conn,
        "INSERT INTO handoff_offers (ringid, account_uuid, to_device, offer, expires_at) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (ringid, account_uuid) DO UPDATE SET to_device = excluded.to_device, offer = excluded.offer,
           expires_at = excluded.expires_at",
        &offer.ringid,
        uuid,
        &offer.to.device_id,
        serde_json::to_string(offer).unwrap_or_default(),
        offer.expires_at.millis()
    )?;
    Ok(())
}

/// Removes the person's offer on this call. Returns whether it still stood.
pub async fn take(conn: &mut Conn, ringid: &str, uuid: &str) -> Result<bool> {
    let expires_at: Option<i64> = maybe!(
        conn,
        "DELETE FROM handoff_offers WHERE ringid = $1 AND account_uuid = $2 RETURNING expires_at",
        ringid,
        uuid
    )?;
    Ok(expires_at.is_some_and(|at| at > now_ms()))
}

pub async fn call_ended(conn: &mut Conn, ringid: &str) -> Result<()> {
    exec!(conn, "DELETE FROM handoff_offers WHERE ringid = $1", ringid)?;
    Ok(())
}

/// Offers to this device, for one that connects after the offer was made (a push woke it).
async fn to_device(conn: &mut Conn, uuid: &str, device_id: &str) -> Result<Vec<HandoffOffer>> {
    let offers: Vec<String> = values!(
        conn,
        "SELECT offer FROM handoff_offers WHERE account_uuid = $1 AND to_device = $2 AND expires_at > $3 ORDER BY ringid",
        uuid,
        device_id,
        now_ms()
    )?;
    Ok(offers
        .iter()
        .filter_map(|offer| serde_json::from_str(offer).ok())
        .collect())
}

// ---- HTTP --------------------------------------------------------------------------------------

/// `POST /v1/calls/{ringid}/handoff`
pub async fn offer(
    app: &AppState,
    auth: &Auth,
    ringid: &str,
    device_id: &str,
) -> ApiResult<OfferedHandoff> {
    if auth.is_silicon() {
        return Err(ApiError::forbidden(
            "Silicons are represented on the server and are on no device.",
        ));
    }
    let uuid = auth.uuid();
    ratelimit::check(app, &format!("handoff:{uuid}"), 20, Duration::from_secs(60)).await?;
    let mut tx = app.db.begin().await?;
    let data = engine::lock_for(&mut tx, ringid, uuid).await?;
    match data.call.state {
        CallState::Ended => return Err(ApiError::call_ended()),
        CallState::Voicemail => return Err(ApiError::conflict("This call is in voicemail.")),
        CallState::Ringing | CallState::Active => {}
    }
    let carrying = data
        .participant(uuid)
        .filter(|p| p.joined())
        .ok_or_else(ApiError::not_participant)?
        .device_id
        .clone();
    if carrying.as_deref() == Some(device_id) {
        return Err(ApiError::conflict("The call is already on that device."));
    }
    let from_id = carrying.unwrap_or_else(|| auth.device_id().to_string());
    let known = sessions::live_for_account(&mut tx, uuid)
        .await?
        .iter()
        .any(|s| s.device_id == device_id);
    if !known {
        return Err(ApiError::not_found("Device"));
    }
    let reachable = !copies::online(&mut tx, &[device_id]).await?.is_empty()
        || sessions::push_targets(&mut tx, uuid)
            .await?
            .iter()
            .any(|t| t.device_id == device_id && t.kind != ring_proto::PushKind::ApnsVoip);
    if !reachable {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            codes::DEVICE_OFFLINE,
            "That device is not connected to Ring.",
        )
        .hint("Open the app there. The call can also be taken from that device."));
    }
    let offer = HandoffOffer {
        ringid: ringid.to_string(),
        from: device_ref(&mut tx, &from_id).await?,
        to: device_ref(&mut tx, device_id).await?,
        expires_at: time(now_ms() + HANDOFF_OFFER_SECONDS as i64 * 1000),
    };
    put(&mut tx, uuid, &offer).await?;
    let call = render(&data, uuid);
    let event = Event::CallHandoffOffered {
        call: call.clone(),
        offer: offer.clone(),
    };
    events::send(&mut tx, uuid, &event).await?;
    tx.commit().await?;
    crate::push::handoff(app, &data, uuid, &offer);
    tracing::info!(ringid, "call offered to another device");
    Ok(OfferedHandoff { call, offer })
}

/// `DELETE /v1/calls/{ringid}/handoff`: the offering device takes the offer back, or the other
/// one turns it down.
pub async fn withdraw(app: &AppState, auth: &Auth, ringid: &str) -> ApiResult<Call> {
    let uuid = auth.uuid();
    let mut tx = app.db.begin().await?;
    let data = engine::lock_for(&mut tx, ringid, uuid).await?;
    if take(&mut tx, ringid, uuid).await? {
        let event = Event::CallHandoffWithdrawn {
            ringid: ringid.to_string(),
            by: device_ref(&mut tx, auth.device_id()).await?,
        };
        events::send(&mut tx, uuid, &event).await?;
    }
    tx.commit().await?;
    Ok(render(&data, uuid))
}

/// What a device that just connected should hear about: the offers made to it while it was away.
pub async fn waiting(app: &AppState, uuid: &str, device_id: &str) -> Result<Vec<Event>> {
    let mut conn = app.db.conn().await?;
    let offers = to_device(&mut conn, uuid, device_id).await?;
    let ringids: Vec<&str> = offers.iter().map(|o| o.ringid.as_str()).collect();
    let calls = super::load_many(&mut conn, &ringids).await?;
    Ok(calls
        .iter()
        .zip(&offers)
        .map(|(data, offer)| Event::CallHandoffOffered {
            call: render(data, uuid),
            offer: offer.clone(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testing::database;
    use ring_proto::DeviceRef;

    fn device(id: &str) -> DeviceRef {
        DeviceRef {
            device_id: id.into(),
            name: None,
            platform: None,
            app: None,
        }
    }

    fn offer(ringid: &str, to: &str, expires_in: i64) -> HandoffOffer {
        HandoffOffer {
            ringid: ringid.into(),
            from: device("dev_a"),
            to: device(to),
            expires_at: time(now_ms() + expires_in),
        }
    }

    #[tokio::test]
    async fn one_offer_per_person_and_call() {
        let Some(test) = database().await else { return };
        let mut conn = test.db.conn().await.unwrap();
        let c = &mut *conn;
        exec!(
            c,
            "INSERT INTO calls (ringid, state, created_by, created_at) VALUES ('ring_1', 'active', 'one', 1)"
        )
        .unwrap();
        put(c, "one", &offer("ring_1", "dev_b", 60_000))
            .await
            .unwrap();
        put(c, "two", &offer("ring_1", "dev_c", 60_000))
            .await
            .unwrap();
        put(c, "one", &offer("ring_1", "dev_d", 60_000))
            .await
            .unwrap();
        assert!(to_device(c, "one", "dev_b").await.unwrap().is_empty());
        assert_eq!(to_device(c, "one", "dev_d").await.unwrap().len(), 1);
        assert!(to_device(c, "two", "dev_d").await.unwrap().is_empty());
        assert!(take(c, "ring_1", "one").await.unwrap());
        assert!(!take(c, "ring_1", "one").await.unwrap());
        call_ended(c, "ring_1").await.unwrap();
        assert!(!take(c, "ring_1", "two").await.unwrap());
        // One that ran out is as good as none.
        put(c, "one", &offer("ring_1", "dev_b", -1)).await.unwrap();
        assert!(to_device(c, "one", "dev_b").await.unwrap().is_empty());
        assert!(!take(c, "ring_1", "one").await.unwrap());
        drop(conn);
        test.remove().await;
    }
}
