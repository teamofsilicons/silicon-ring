//! Moving a call between this account's devices: asking another device to take the call from
//! here ("Move call"), being asked, and `com.teamofsilicons.ring:/call/…` links.
//!
//! Nothing moves until the device asked takes the call with `POST /v1/calls/{ringid}/media`. An
//! offer is over when that happens, when either side drops it, and by itself after a minute.

use super::*;

use ring_proto::HandoffOffer;

use crate::ui::handoff::OfferDialog;

/// The links that open a call in Ring's native apps.
const LINK_SCHEME: &str = "com.teamofsilicons.ring";

pub(super) struct OfferedHere {
    id: u64,
    ringid: String,
    dialog: OfferDialog,
}

pub(super) struct OfferedAway {
    id: u64,
    offer: HandoffOffer,
}

/// How long an offer still stands. The clock of this computer may be off, so it is held to what
/// the server allows.
fn remaining(offer: &HandoffOffer) -> Duration {
    let most = ring_proto::HANDOFF_OFFER_SECONDS as i64 * 1000;
    let left = offer.expires_at.millis() - ring_proto::Time::now().millis();
    Duration::from_millis(left.clamp(1_000, most) as u64)
}

/// The ringid in a `com.teamofsilicons.ring:/call/<ringid>` link.
pub fn linked_call(link: &str) -> Option<String> {
    let (scheme, rest) = link.split_once(':')?;
    if !scheme.eq_ignore_ascii_case(LINK_SCHEME) {
        return None;
    }
    let path = rest.split(['?', '#']).next()?.trim_start_matches('/');
    let ringid = path.strip_prefix("call/")?.trim_end_matches('/');
    let valid = !ringid.is_empty()
        && ringid.len() <= 128
        && ringid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    valid.then(|| ringid.to_string())
}

impl App {
    // ---- offering this call to another device ---------------------------------------------------

    /// The devices a call can move to from here: every other one with an app.
    pub fn other_devices(&self, devices: Vec<Device>) -> Vec<Device> {
        let mine = self.my_device_id();
        devices
            .into_iter()
            .filter(|device| device.device_id != mine && device.platform != Some(Platform::Cli))
            .collect()
    }

    /// Asks `device` to take the call from here.
    pub fn offer_handoff(&self, device: &Device) {
        let Some(ringid) = self.active_ringid() else {
            return;
        };
        let name = widgets::device_label(&widgets::device_ref(device));
        let device_id = device.device_id.clone();
        let client = self.client();
        let app = self.clone();
        glib::spawn_future_local(async move {
            let offered =
                runtime::run(async move { client.offer_handoff(&ringid, &device_id).await }).await;
            match offered {
                Ok(offered) => app.show_offered_away(offered.offer),
                Err(err) if err.code() == codes::DEVICE_OFFLINE => app.toast(&format!(
                    "{name} isn\u{2019}t connected to Ring. Open the app there and try again."
                )),
                Err(err) => app.error(&err),
            }
        });
    }

    /// "Asking …" on the call screen, for the call this device carries. The same offer comes
    /// with the response and as an event.
    fn show_offered_away(&self, offer: HandoffOffer) {
        if self.active_ringid().as_deref() != Some(offer.ringid.as_str()) {
            return;
        }
        let known = self
            .0
            .offered_away
            .borrow()
            .as_ref()
            .is_some_and(|away| away.offer == offer);
        if known {
            return;
        }
        let id = self.next_offer_id();
        let left = remaining(&offer);
        self.window()
            .call
            .set_asking(Some(&widgets::device_label(&offer.to)));
        self.0.offered_away.replace(Some(OfferedAway { id, offer }));
        let app = self.clone();
        glib::timeout_add_local_once(left, move || {
            let current = app.0.offered_away.borrow().as_ref().map(|away| away.id);
            if current == Some(id) {
                app.offer_not_taken();
            }
        });
    }

    /// Cancel, while another device is asked to take the call.
    pub fn withdraw_handoff(&self) {
        let Some(away) = self.take_offered_away() else {
            return;
        };
        self.end_offer(&away.offer.ringid);
    }

    fn offer_not_taken(&self) {
        if let Some(away) = self.take_offered_away() {
            self.toast(&format!(
                "{} didn\u{2019}t take the call",
                widgets::device_label(&away.offer.to)
            ));
        }
    }

    fn take_offered_away(&self) -> Option<OfferedAway> {
        let away = self.0.offered_away.take()?;
        self.window().call.set_asking(None);
        Some(away)
    }

    // ---- being offered a call -------------------------------------------------------------------

    /// One of this account's devices offered a call to another.
    pub(super) fn handoff_offered(&self, call: &Call, offer: HandoffOffer) {
        if offer.to.device_id != self.my_device_id() {
            // It takes the place of an offer to this device.
            self.drop_offered_here(&offer.ringid);
            self.show_offered_away(offer);
            return;
        }
        if self.active_ringid().as_deref() == Some(offer.ringid.as_str()) {
            return;
        }
        if let Some(before) = self.0.offered_here.take() {
            self.close_offered_here(before);
        }
        let id = self.next_offer_id();
        let names = widgets::sentence_names(&widgets::people_on(call, &self.my_uuid()));
        let title = format!("Continue your call with {names} here?");
        let from = format!("On {}", widgets::device_label(&offer.from));
        let window = self.window();
        // A window closed to the background still says it is active.
        let in_front = window.window.is_visible() && window.window.is_active();
        self.0.offered_here.replace(Some(OfferedHere {
            id,
            ringid: offer.ringid.clone(),
            dialog: OfferDialog::new(&offer.ringid, &title, &from),
        }));
        self.show_offered_here();
        if !in_front {
            self.0.notifier.show(
                &self.0.gtk,
                Note {
                    id: note_id(&offer.ringid),
                    title,
                    body: from,
                    kind: NoteKind::Handoff,
                    target: offer.ringid.clone(),
                },
            );
        }
        let app = self.clone();
        glib::timeout_add_local_once(remaining(&offer), move || {
            let here = app
                .0
                .offered_here
                .borrow_mut()
                .take_if(|here: &mut OfferedHere| here.id == id);
            if let Some(here) = here {
                app.close_offered_here(here);
            }
        });
    }

    /// The question about an offer that stands, once there is a window to ask it in.
    pub fn show_offered_here(&self) {
        let window = self.window();
        if window.window.is_visible()
            && let Some(here) = self.0.offered_here.borrow().as_ref()
        {
            here.dialog.present(&window.window);
        }
    }

    /// Take call, in the dialog or the notification.
    pub fn take_call(&self, ringid: &str) {
        self.drop_offered_here(ringid);
        if self.active_ringid().as_deref() == Some(ringid) {
            self.show_call();
            return;
        }
        self.present();
        if self.has_active_call() {
            // This computer cannot take it, so the other device need not wait.
            self.end_offer(ringid);
        }
        self.switch_here(ringid.to_string());
    }

    /// Not now, in the dialog or the notification.
    pub fn refuse_handoff(&self, ringid: &str) {
        if self.drop_offered_here(ringid) {
            self.end_offer(ringid);
        }
    }

    /// Tells the server the offer is over: taken back, or turned down.
    fn end_offer(&self, ringid: &str) {
        let client = self.client();
        let ringid = ringid.to_string();
        runtime::spawn(async move {
            // It ends by itself within the minute in any case.
            if let Err(err) = client.withdraw_handoff(&ringid).await {
                tracing::info!("ending the offer of {ringid} failed: {err}");
            }
        });
    }

    pub(super) fn handoff_withdrawn(&self, ringid: &str, by: &DeviceRef) {
        self.drop_offered_here(ringid);
        let refused = self
            .0
            .offered_away
            .borrow()
            .as_ref()
            .filter(|away| away.offer.ringid == ringid)
            .map(|away| away.offer.to.device_id == by.device_id);
        match refused {
            Some(true) => self.offer_not_taken(),
            // Taken back from another of this account's devices.
            Some(false) => {
                self.take_offered_away();
            }
            None => {}
        }
    }

    fn drop_offered_here(&self, ringid: &str) -> bool {
        let here = self
            .0
            .offered_here
            .borrow_mut()
            .take_if(|here: &mut OfferedHere| here.ringid == ringid);
        let there_was = here.is_some();
        if let Some(here) = here {
            self.close_offered_here(here);
        }
        there_was
    }

    fn close_offered_here(&self, here: OfferedHere) {
        here.dialog.close();
        self.0
            .notifier
            .withdraw(&self.0.gtk, &note_id(&here.ringid));
    }

    /// The call moved or ended, so nothing about it is offered any more.
    pub(super) fn drop_offers_of(&self, ringid: &str) {
        self.drop_offered_here(ringid);
        let away = self
            .0
            .offered_away
            .borrow()
            .as_ref()
            .is_some_and(|away| away.offer.ringid == ringid);
        if away {
            self.take_offered_away();
        }
    }

    /// Offers stand while this account is on the call.
    pub(super) fn keep_offers_of(&self, call: &Call) {
        let me = self.my_uuid();
        let on_it = matches!(call.state, CallState::Ringing | CallState::Active)
            && call
                .participants
                .iter()
                .any(|p| p.account.uuid == me && p.state == ParticipantState::Joined);
        if !on_it {
            self.drop_offers_of(&call.ringid);
        }
    }

    pub(super) fn drop_offers(&self) {
        if let Some(here) = self.0.offered_here.take() {
            self.close_offered_here(here);
        }
        self.take_offered_away();
    }

    fn next_offer_id(&self) -> u64 {
        let id = self.0.offer_ids.get() + 1;
        self.0.offer_ids.set(id);
        id
    }

    // ---- links ------------------------------------------------------------------------------------

    /// `com.teamofsilicons.ring:/call/<ringid>`: brings Ring to that call.
    pub fn open_link(&self, link: &str) {
        self.present();
        let Some(ringid) = linked_call(link) else {
            tracing::info!("ignoring a link Ring does not know");
            return;
        };
        if self.0.me.borrow().is_some() && self.0.online.get() {
            self.open_linked_call(ringid);
        } else {
            // Followed once Ring is signed in and connected.
            self.0.link.replace(Some(ringid));
        }
    }

    pub(super) fn follow_waiting_link(&self) {
        let Some(ringid) = self.0.link.take() else {
            return;
        };
        let app = self.clone();
        // An offer that stands arrives right after the connection does.
        glib::timeout_add_local_once(Duration::from_millis(500), move || {
            app.open_linked_call(ringid);
        });
    }

    /// Takes the call when it is offered to this device; else shows it, with the prompt to
    /// switch when it is on another device.
    fn open_linked_call(&self, ringid: String) {
        if self.active_ringid().as_deref() == Some(ringid.as_str()) {
            self.show_call();
            return;
        }
        let offered = self
            .0
            .offered_here
            .borrow()
            .as_ref()
            .is_some_and(|here| here.ringid == ringid);
        if offered {
            self.take_call(&ringid);
            return;
        }
        let ringing = self
            .0
            .incoming
            .borrow()
            .iter()
            .find(|(_, window)| window.ringid() == ringid)
            .map(|(id, _)| id.clone());
        if let Some(invitation_id) = ringing {
            self.show_incoming(&invitation_id);
            return;
        }
        let client = self.client();
        let app = self.clone();
        glib::spawn_future_local(async move {
            match runtime::run(async move { client.call(&ringid).await }).await {
                Ok(call) => {
                    app.call_changed(call.clone());
                    crate::ui::details::present(&call);
                }
                Err(err) if matches!(err.code(), codes::NOT_FOUND | codes::NOT_PARTICIPANT) => {
                    app.toast("This call isn\u{2019}t yours, or it no longer exists.");
                }
                Err(err) => app.error(&err),
            }
        });
    }
}

fn note_id(ringid: &str) -> String {
    format!("handoff-{ringid}")
}

#[cfg(test)]
mod tests {
    use super::linked_call;

    #[test]
    fn links_name_a_call() {
        let ringid = Some("ring_01k8abc".to_string());
        for link in [
            "com.teamofsilicons.ring:/call/ring_01k8abc",
            "com.teamofsilicons.ring://call/ring_01k8abc",
            "com.teamofsilicons.ring:///call/ring_01k8abc/",
            "COM.TeamOfSilicons.Ring:/call/ring_01k8abc?from=beetle",
        ] {
            assert_eq!(linked_call(link), ringid, "{link}");
        }
        for link in [
            "https://ring.teamofsilicons.com/call/ring_01k8abc",
            "com.teamofsilicons.ring:/call/",
            "com.teamofsilicons.ring:/call/../v1/session",
            "com.teamofsilicons.ring:/call/ring_1/x",
            "com.teamofsilicons.ring:/settings/ring_1",
            "ring_01k8abc",
        ] {
            assert_eq!(linked_call(link), None, "{link}");
        }
    }
}
