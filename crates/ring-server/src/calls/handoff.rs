//! Moving a call between one person's devices, whichever app is on them.
//!
//! A device takes a call with `POST /v1/calls/{ringid}/media` (`engine::media`). This is the other
//! direction: a device offers the call to another, which then takes it the same way. An offer moves
//! nothing by itself; the call stays where it is until the other device takes it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use axum::http::StatusCode;
use ring_proto::{
    Call, CallState, Event, HANDOFF_OFFER_SECONDS, HandoffOffer, OfferedHandoff, codes,
};

use super::{device_ref, engine::load_for, load_rendered};
use crate::app::AppState;
use crate::error::{ApiError, ApiResult};
use crate::extract::Auth;
use crate::sessions;
use crate::util::{now_ms, time};

/// Offers standing right now, one per person and call. Calls do not outlive the server process, so
/// neither do these.
#[derive(Default)]
pub struct Offers {
    standing: Mutex<HashMap<(String, String), HandoffOffer>>,
}

impl Offers {
    fn put(&self, uuid: &str, offer: HandoffOffer) {
        let mut standing = self.standing.lock().unwrap_or_else(|p| p.into_inner());
        let now = now_ms();
        standing.retain(|_, o| o.expires_at.millis() > now);
        standing.insert((offer.ringid.clone(), uuid.to_string()), offer);
    }

    /// Removes the person's offer on this call, returning it if it still stood.
    pub fn take(&self, ringid: &str, uuid: &str) -> Option<HandoffOffer> {
        self.standing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(ringid.to_string(), uuid.to_string()))
            .filter(|o| o.expires_at.millis() > now_ms())
    }

    pub fn call_ended(&self, ringid: &str) {
        self.standing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(r, _), _| r != ringid);
    }

    /// Offers to this device, for one that connects after the offer was made (a push woke it).
    fn to_device(&self, uuid: &str, device_id: &str) -> Vec<HandoffOffer> {
        let now = now_ms();
        self.standing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|((_, owner), o)| {
                owner == uuid && o.to.device_id == device_id && o.expires_at.millis() > now
            })
            .map(|(_, o)| o.clone())
            .collect()
    }
}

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
    app.limiter
        .check(&format!("handoff:{uuid}"), 20, Duration::from_secs(60))?;
    let _guard = app.call_locks.lock(ringid).await;
    let data = load_for(app, ringid, uuid)?;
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
    let (target, reachable, from, to) = app.db.with(|c| -> rusqlite::Result<_> {
        let target = sessions::live_for_account(c, uuid)?
            .into_iter()
            .find(|s| s.device_id == device_id);
        let reachable = app.hub.is_online(device_id)
            || sessions::push_targets(c, uuid)?
                .iter()
                .any(|t| t.device_id == device_id && t.kind != ring_proto::PushKind::ApnsVoip);
        Ok((
            target,
            reachable,
            device_ref(c, &from_id)?,
            device_ref(c, device_id)?,
        ))
    })?;
    if target.is_none() {
        return Err(ApiError::not_found("Device"));
    }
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
        from,
        to,
        expires_at: time(now_ms() + HANDOFF_OFFER_SECONDS as i64 * 1000),
    };
    app.offers.put(uuid, offer.clone());
    drop(_guard);
    let (data, call) = load_rendered(app, ringid, uuid)?.ok_or_else(ApiError::internal)?;
    app.hub.send_account(
        uuid,
        &Event::CallHandoffOffered {
            call: call.clone(),
            offer: offer.clone(),
        },
    );
    crate::push::handoff(app, &data, uuid, &offer);
    tracing::info!(ringid, "call offered to another device");
    Ok(OfferedHandoff { call, offer })
}

/// `DELETE /v1/calls/{ringid}/handoff`: the offering device takes the offer back, or the other
/// one turns it down.
pub async fn withdraw(app: &AppState, auth: &Auth, ringid: &str) -> ApiResult<Call> {
    let uuid = auth.uuid();
    load_for(app, ringid, uuid)?;
    if app.offers.take(ringid, uuid).is_some() {
        let by = app.db.with(|c| device_ref(c, auth.device_id()))?;
        app.hub.send_account(
            uuid,
            &Event::CallHandoffWithdrawn {
                ringid: ringid.to_string(),
                by,
            },
        );
    }
    Ok(load_rendered(app, ringid, uuid)?
        .ok_or_else(ApiError::internal)?
        .1)
}

/// What a device that just connected should hear about: the offers made to it while it was away.
pub fn waiting(app: &AppState, uuid: &str, device_id: &str) -> Vec<Event> {
    app.offers
        .to_device(uuid, device_id)
        .into_iter()
        .filter_map(|offer| {
            let (_, call) = load_rendered(app, &offer.ringid, uuid).ok().flatten()?;
            Some(Event::CallHandoffOffered { call, offer })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[test]
    fn one_offer_per_person_and_call() {
        let offers = Offers::default();
        offers.put("one", offer("ring_1", "dev_b", 60_000));
        offers.put("two", offer("ring_1", "dev_c", 60_000));
        offers.put("one", offer("ring_1", "dev_d", 60_000));
        assert!(offers.to_device("one", "dev_b").is_empty());
        assert_eq!(offers.to_device("one", "dev_d").len(), 1);
        assert!(offers.to_device("two", "dev_d").is_empty());
        assert_eq!(offers.take("ring_1", "one").unwrap().to.device_id, "dev_d");
        assert!(offers.take("ring_1", "one").is_none());
        offers.call_ended("ring_1");
        assert!(offers.take("ring_1", "two").is_none());
    }

    #[test]
    fn an_expired_offer_is_gone() {
        let offers = Offers::default();
        offers.put("one", offer("ring_1", "dev_b", -1));
        assert!(offers.to_device("one", "dev_b").is_empty());
        assert!(offers.take("ring_1", "one").is_none());
    }
}
