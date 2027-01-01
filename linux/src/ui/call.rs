//! The call screen: outgoing ringing, voicemail recording and the live call, with the people in the
//! middle. With somebody's camera or screen on, the video takes their place (`stage`). What is being
//! said does not show here: people read it in the call's details once the call is over.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use ring_core::media::{self, AudioDevice, MediaState};
use ring_core::video::Frame;
use ring_proto::{
    Account, AccountKind, Call, CallState, Device, InvitationState, ParticipantState,
};

use crate::app::App;
use crate::runtime;
use crate::ui::dialer;
use crate::ui::recording;
use crate::ui::stage::{SelfView, Stage};
use crate::ui::widgets;
use crate::ui::wrap::WrapLayout;
use crate::{APP_ID, frames};

const CAMERA_ON: &str = "Turn the camera off";
const CAMERA_OFF: &str = "Turn the camera on";
const SHARE: &str = "Share your screen";
const STOP_SHARING: &str = "Stop sharing your screen";

struct Tile {
    frame: gtk::Box,
    muted: gtk::Image,
}

#[derive(Default)]
struct ViewState {
    call: Option<Call>,
    me: String,
    local_identity: Option<String>,
    tiles: HashMap<String, Tile>,
    remote_muted: HashMap<String, bool>,
    /// What others show, by LiveKit identity: their camera (false) or their screen (true).
    cameras: HashMap<String, bool>,
    /// This device's own camera is on.
    own_camera: bool,
    /// This computer's screen is shared, in place of its camera.
    sharing: bool,
    /// What the server knows about (`Meta.features`).
    features: Features,
    /// Silicons on the call see this computer's camera and screen.
    silicons_see: bool,
    ended: bool,
}

/// What the server can do beyond the first v1, as far as the call screen shows it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Features {
    /// Cameras.
    pub video: bool,
    pub screen_share: bool,
    /// Moving calls.
    pub handoff: bool,
}

struct Inner {
    root: adw::ToolbarView,
    status: gtk::Label,
    timer: gtk::Label,
    media_label: gtk::Label,
    /// "Recorded · Transcribed" on the outgoing and in-call screens.
    recorded: gtk::Box,
    status_line: gtk::Box,
    move_call: gtk::MenuButton,
    asking: adw::Banner,
    /// "You're sharing your screen."
    sharing: adw::Banner,
    people: gtk::FlowBox,
    voicemail_note: gtk::Box,
    /// The people and the note, in the middle while the stage is not there.
    talk: gtk::Box,
    stage: Stage,
    /// The people, the note and the stage: what the self view lies over without a stage.
    middle: gtk::Overlay,
    self_view: SelfView,
    /// Under the video: what silicons get of it.
    silicon_note: gtk::Label,
    controls: gtk::Box,
    mute: gtk::ToggleButton,
    camera: gtk::ToggleButton,
    camera_box: gtk::Box,
    share: gtk::ToggleButton,
    share_box: gtk::Box,
    /// The person is being asked what to share.
    choosing: Cell<bool>,
    /// Set while the mute control is changed to show the call's state rather than by the person.
    syncing: Rc<Cell<bool>>,
    mute_box: gtk::Box,
    level: gtk::LevelBar,
    devices_box: gtk::Box,
    people_box: gtk::Box,
    hangup_box: gtk::Box,
    done_box: gtk::Box,
    state: RefCell<ViewState>,
    timer_source: RefCell<Option<glib::SourceId>>,
}

#[derive(Clone)]
pub struct CallView(Rc<Inner>);

fn control(button: &impl IsA<gtk::Widget>, label: &str) -> gtk::Box {
    let column = gtk::Box::new(gtk::Orientation::Vertical, 6);
    column.set_halign(gtk::Align::Center);
    button.set_halign(gtk::Align::Center);
    column.append(button);
    let caption = gtk::Label::new(Some(label));
    caption.add_css_class("control-label");
    column.append(&caption);
    column
}

fn round_button(icon: &str, tooltip: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.add_css_class("call-control");
    button.set_tooltip_text(Some(tooltip));
    button
}

impl CallView {
    pub fn new() -> CallView {
        let back = gtk::Button::from_icon_name("go-previous-symbolic");
        back.set_tooltip_text(Some("Back to Recents (the call continues)"));
        back.connect_clicked(|_| App::get().show_home());
        let header = adw::HeaderBar::builder().show_title(false).build();
        header.pack_start(&back);
        let move_call = gtk::MenuButton::builder()
            .child(
                &adw::ButtonContent::builder()
                    .icon_name(format!("{APP_ID}-move-symbolic"))
                    .label("Move call")
                    .build(),
            )
            .tooltip_text("Continue this call on another of your devices")
            .visible(false)
            .build();
        let devices = gtk::Popover::new();
        devices.connect_show(fill_move_menu);
        move_call.set_popover(Some(&devices));
        header.pack_end(&move_call);

        let asking = adw::Banner::new("");
        // The title carries a device's name, so it is plain text, never markup.
        asking.set_use_markup(false);
        asking.set_button_label(Some("Cancel"));
        asking.connect_button_clicked(|_| App::get().withdraw_handoff());

        let sharing = adw::Banner::new("You\u{2019}re sharing your screen.");
        sharing.set_button_label(Some("Stop sharing"));
        sharing.connect_button_clicked(|_| App::get().stop_sharing());

        let status = gtk::Label::new(None);
        status.add_css_class("pixel");
        status.add_css_class("large");
        let timer = gtk::Label::new(None);
        timer.add_css_class("pixel");
        timer.add_css_class("timer");
        let status_line = gtk::Box::new(gtk::Orientation::Vertical, 4);
        status_line.set_halign(gtk::Align::Center);
        status_line.append(&status);
        status_line.append(&timer);
        let recorded = recording::indicator();
        recorded.set_halign(gtk::Align::Center);
        recorded.set_visible(false);
        status_line.append(&recorded);
        let media_label = gtk::Label::new(None);
        media_label.add_css_class("pixel");
        media_label.add_css_class("tiny");
        media_label.add_css_class("muted");
        status_line.append(&media_label);

        let people = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .halign(gtk::Align::Center)
            .homogeneous(true)
            .max_children_per_line(4)
            .min_children_per_line(1)
            .column_spacing(24)
            .row_spacing(16)
            .build();
        // The window's least height counts the people in a single column, which would push the
        // controls out of the window. In a scroller they only take the height there is.
        let people_view = gtk::Viewport::builder().child(&people).build();
        let people_row = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .child(&people_view)
            .build();
        let (row, view) = (people_row.downgrade(), people_view.downgrade());
        people_row.vadjustment().connect_changed(move |adjustment| {
            let (Some(row), Some(view)) = (row.upgrade(), view.upgrade()) else {
                return;
            };
            // The rings around the avatars go past the row, so it only cuts them to scroll.
            let overflow = if adjustment.upper() > adjustment.page_size() {
                gtk::Overflow::Hidden
            } else {
                gtk::Overflow::Visible
            };
            row.set_overflow(overflow);
            view.set_overflow(overflow);
        });

        let voicemail_note = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        voicemail_note.set_halign(gtk::Align::Center);
        let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        dot.add_css_class("recording-dot");
        dot.set_valign(gtk::Align::Center);
        voicemail_note.append(&dot);
        voicemail_note.append(&widgets::pixel("Leave a message after the beep"));
        voicemail_note.set_visible(false);

        // Video
        let stage = Stage::new();
        stage.root().set_visible(false);
        let talk = gtk::Box::new(gtk::Orientation::Vertical, 18);
        talk.set_vexpand(true);
        talk.set_valign(gtk::Align::Center);
        talk.append(&people_row);
        talk.append(&voicemail_note);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(&talk);
        body.append(stage.root());
        let middle = gtk::Overlay::builder().child(&body).build();
        let self_view = SelfView::new();
        self_view.lie_over(&middle);

        let silicon_note = widgets::label("", &["muted"]);
        silicon_note.set_halign(gtk::Align::Center);
        silicon_note.set_visible(false);

        // Controls
        let mute = gtk::ToggleButton::builder()
            .icon_name("audio-input-microphone-symbolic")
            .tooltip_text("Mute")
            .build();
        mute.add_css_class("call-control");
        let syncing = Rc::new(Cell::new(false));
        let guard = syncing.clone();
        mute.connect_toggled(move |button| {
            button.set_icon_name(if button.is_active() {
                "microphone-disabled-symbolic"
            } else {
                "audio-input-microphone-symbolic"
            });
            if !guard.get() {
                App::get().set_muted(button.is_active());
            }
        });
        let level = gtk::LevelBar::builder()
            .min_value(0.0)
            .max_value(1.0)
            .width_request(40)
            .build();
        level.set_halign(gtk::Align::Center);
        let mute_box = control(&mute, "Mute");
        mute_box.append(&level);

        let camera = gtk::ToggleButton::builder()
            .icon_name("camera-video-symbolic")
            .tooltip_text(CAMERA_OFF)
            .build();
        camera.add_css_class("call-control");
        let guard = syncing.clone();
        camera.connect_toggled(move |button| {
            button.set_tooltip_text(Some(if button.is_active() {
                CAMERA_ON
            } else {
                CAMERA_OFF
            }));
            if !guard.get() {
                App::get().set_camera(button.is_active());
            }
        });
        let camera_box = control(&camera, "Camera");
        camera_box.set_visible(false);

        let share = gtk::ToggleButton::builder()
            .icon_name(format!("{APP_ID}-share-symbolic"))
            .tooltip_text(SHARE)
            .build();
        share.add_css_class("call-control");
        let guard = syncing.clone();
        share.connect_toggled(move |_| {
            if !guard.get() {
                App::get().toggle_sharing();
            }
        });
        let share_box = control(&share, "Share");
        share_box.set_visible(false);

        let devices = gtk::MenuButton::builder()
            .icon_name("audio-speakers-symbolic")
            .tooltip_text("Audio devices")
            .build();
        devices.add_css_class("call-control");
        devices.set_direction(gtk::ArrowType::Up);
        let popover = gtk::Popover::new();
        popover.connect_show(rebuild_device_menu);
        devices.set_popover(Some(&popover));
        let devices_box = control(&devices, "Audio");

        let people_button = round_button(
            &format!("{APP_ID}-people-symbolic"),
            "See who is on this call, and add or remove people",
        );
        people_button.connect_clicked(|_| dialer::present(dialer::Mode::Invite));
        let people_box = control(&people_button, "People");

        let hangup = round_button("call-stop-symbolic", "Hang up");
        hangup.add_css_class("hangup");
        hangup.add_css_class("big");
        hangup.connect_clicked(|_| App::get().hang_up());
        let hangup_box = control(&hangup, "End");

        let done = round_button("object-select-symbolic", "Finish and send the message");
        done.add_css_class("suggested-action");
        done.add_css_class("big");
        done.connect_clicked(|_| App::get().hang_up());
        let done_box = control(&done, "Done");

        let controls = gtk::Box::builder()
            .layout_manager(&WrapLayout::new())
            .build();
        controls.set_margin_top(8);
        controls.set_margin_bottom(28);
        for part in [
            &mute_box,
            &camera_box,
            &share_box,
            &devices_box,
            &people_box,
            &hangup_box,
            &done_box,
        ] {
            controls.append(part);
        }

        let column = gtk::Box::new(gtk::Orientation::Vertical, 18);
        column.set_margin_start(16);
        column.set_margin_end(16);
        column.append(&status_line);
        column.append(&middle);
        column.append(&silicon_note);
        column.append(&controls);

        let root = adw::ToolbarView::new();
        root.add_top_bar(&header);
        root.add_top_bar(&asking);
        root.add_top_bar(&sharing);
        root.set_content(Some(&column));

        CallView(Rc::new(Inner {
            root,
            status,
            timer,
            media_label,
            recorded,
            status_line,
            move_call,
            asking,
            sharing,
            people,
            voicemail_note,
            talk,
            stage,
            middle,
            self_view,
            silicon_note,
            controls,
            mute,
            camera,
            camera_box,
            share,
            share_box,
            choosing: Cell::new(false),
            syncing,
            mute_box,
            level,
            devices_box,
            people_box,
            hangup_box,
            done_box,
            state: RefCell::default(),
            timer_source: RefCell::default(),
        }))
    }

    pub fn root(&self) -> &adw::ToolbarView {
        &self.0.root
    }

    fn clear(&self) {
        if let Some(source) = self.0.timer_source.take() {
            source.remove();
        }
        self.0.people.remove_all();
        self.0.timer.set_label("");
        self.0.media_label.set_label("");
        self.0.level.set_value(0.0);
        self.set_muted(false);
        self.set_held(false);
        self.show_camera(false);
        self.show_sharing(false, false);
        self.set_asking(None);
        self.0.move_call.set_visible(false);
        {
            let mut state = self.0.state.borrow_mut();
            *state = ViewState {
                me: std::mem::take(&mut state.me),
                features: state.features,
                ..Default::default()
            };
        }
        self.0.stage.set_people(&[]);
        self.arrange();
    }

    pub fn set_features(&self, features: Features) {
        self.0.state.borrow_mut().features = features;
        self.sync_call_buttons();
    }

    /// Whether silicons on this call see this computer's camera and screen, as its media grant
    /// says.
    pub fn set_silicons_see(&self, see: bool) {
        self.0.state.borrow_mut().silicons_see = see;
        self.arrange();
        self.sync_call_buttons();
    }

    /// The moment "Call" is pressed, before the server answers.
    pub fn show_dialing(&self, to: &str) {
        self.clear();
        let kind = if to.starts_with("si:") {
            AccountKind::Silicon
        } else {
            AccountKind::Carbon
        };
        let placeholder = Account {
            uuid: String::new(),
            id: to.to_string(),
            kind,
            display_name: None,
            pfp_url: None,
        };
        self.add_tile(&placeholder, true, true);
        self.0.status.set_label("CALLING…");
        self.0.recorded.set_visible(true);
        self.0.voicemail_note.set_visible(false);
        self.show_controls(false, false, false, true, false);
    }

    pub fn load(&self, call: &Call, me: &str, identity: Option<&str>) {
        self.clear();
        {
            let mut state = self.0.state.borrow_mut();
            state.me = me.to_string();
            state.local_identity = identity.map(str::to_string);
        }
        self.update(call);
    }

    pub fn set_local_identity(&self, identity: &str) {
        self.0.state.borrow_mut().local_identity = Some(identity.to_string());
    }

    fn show_controls(&self, mute: bool, devices: bool, people: bool, hangup: bool, done: bool) {
        self.0.mute_box.set_visible(mute);
        self.0.devices_box.set_visible(devices);
        self.0.people_box.set_visible(people);
        self.0.hangup_box.set_visible(hangup);
        self.0.done_box.set_visible(done);
        self.0
            .controls
            .set_visible(mute || devices || people || hangup || done);
        self.sync_call_buttons();
    }

    /// The camera, Share and Move call: only while ringing or on the call, and Share only on it.
    /// The camera and the screen are for someone who can see them, on the call or being rung, but
    /// their controls stay while they are on so they can be turned off.
    fn sync_call_buttons(&self) {
        let state = self.0.state.borrow();
        let live = state.call.as_ref().filter(|call| {
            !state.ended && matches!(call.state, CallState::Ringing | CallState::Active)
        });
        let seen = live.is_some_and(|call| {
            widgets::people_on(call, &state.me)
                .iter()
                .any(|account| account.kind == AccountKind::Carbon || state.silicons_see)
        });
        let features = state.features;
        self.0
            .camera_box
            .set_visible(live.is_some() && features.video && (seen || state.own_camera));
        let active = live.is_some_and(|call| call.state == CallState::Active);
        self.0
            .share_box
            .set_visible(active && features.screen_share && (seen || state.sharing));
        self.0
            .move_call
            .set_visible(live.is_some() && features.handoff);
    }

    fn add_tile(&self, account: &Account, large: bool, ringing: bool) {
        let column = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let (frame, _) = widgets::ringed_avatar(account, if large { 120 } else { 88 });
        if ringing {
            frame.add_css_class("ringing");
        }
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&frame));
        let muted = gtk::Image::from_icon_name("microphone-disabled-symbolic");
        muted.add_css_class("osd");
        muted.add_css_class("circular");
        muted.set_halign(gtk::Align::End);
        muted.set_valign(gtk::Align::End);
        muted.set_visible(false);
        overlay.add_overlay(&muted);
        overlay.set_halign(gtk::Align::Center);
        column.append(&overlay);
        column.append(&widgets::identity_block(
            account,
            if large { "hero" } else { "medium" },
        ));
        self.0.people.append(&column);
        // A homogeneous FlowBox is as wide as its column count, so it only centres the tiles
        // when that count matches them.
        let mut count = 0u32;
        let mut child = self.0.people.first_child();
        while let Some(widget) = child {
            count += 1;
            child = widget.next_sibling();
        }
        self.0.people.set_max_children_per_line(count.clamp(1, 4));
        self.0
            .state
            .borrow_mut()
            .tiles
            .insert(account.uuid.clone(), Tile { frame, muted });
    }

    pub fn update(&self, call: &Call) {
        let me = self.0.state.borrow().me.clone();
        let outgoing = call.created_by.uuid == me;
        self.0.state.borrow_mut().call = Some(call.clone());
        self.0.state.borrow_mut().ended = false;

        // People: everyone but me who has joined, then whoever is still being rung.
        self.0.people.remove_all();
        self.0.state.borrow_mut().tiles.clear();
        let mut on_stage: Vec<(Account, bool)> = Vec::new();
        let joined: Vec<&Account> = call
            .participants
            .iter()
            .filter(|p| p.state == ParticipantState::Joined && p.account.uuid != me)
            .map(|p| &p.account)
            .collect();
        let ringing: Vec<&Account> = call
            .invitations
            .iter()
            .filter(|i| {
                i.state == InvitationState::Ringing
                    && i.to.uuid != me
                    && !joined.iter().any(|a| a.uuid == i.to.uuid)
            })
            .map(|i| &i.to)
            .collect();
        let large = joined.len() + ringing.len() <= 1;
        for account in &joined {
            self.add_tile(account, large, false);
            on_stage.push(((*account).clone(), false));
        }
        for account in &ringing {
            self.add_tile(account, large, true);
            on_stage.push(((*account).clone(), true));
        }
        if joined.is_empty() && ringing.is_empty() {
            // A voicemail or a callee who already declined: still show who was called.
            if let Some(other) = widgets::others(call, &me).first() {
                self.add_tile(other, true, false);
                on_stage.push((other.clone(), false));
            }
        }
        self.0.stage.set_people(&on_stage);
        let muted: Vec<(String, bool)> = self
            .0
            .state
            .borrow()
            .remote_muted
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        for (identity, is_muted) in muted {
            self.set_remote_muted(&identity, is_muted);
        }

        self.0.recorded.set_visible(call.state != CallState::Ended);
        match call.state {
            CallState::Ringing => {
                let rung = call
                    .invitations
                    .iter()
                    .any(|i| i.state == InvitationState::Ringing);
                self.0.status.set_label(if outgoing && !rung {
                    "CALLING…"
                } else {
                    "RINGING"
                });
                self.0.voicemail_note.set_visible(false);
                self.show_controls(true, true, false, true, false);
            }
            CallState::Active => {
                self.0.status.set_label("ON CALL");
                self.0.voicemail_note.set_visible(false);
                self.show_controls(true, true, true, true, false);
                self.start_timer(call);
            }
            CallState::Voicemail => {
                let reason = call
                    .invitations
                    .iter()
                    .find(|i| i.from.uuid == me && i.to.uuid != me)
                    .map(|i| match (i.state, i.reason.as_deref()) {
                        (InvitationState::Busy, _) => "BUSY".to_string(),
                        (InvitationState::Declined, Some(r)) if !r.is_empty() => {
                            format!("DECLINED · {r}")
                        }
                        (InvitationState::Declined, _) => "DECLINED".to_string(),
                        _ => "NO ANSWER".to_string(),
                    })
                    .unwrap_or_else(|| "VOICEMAIL".to_string());
                self.0.status.set_label(&reason);
                self.0.voicemail_note.set_visible(outgoing);
                self.show_controls(false, true, false, !outgoing, outgoing);
            }
            CallState::Ended => self.show_ended(call, &me),
        }
        self.arrange();
    }

    fn start_timer(&self, call: &Call) {
        if self.0.timer_source.borrow().is_some() {
            return;
        }
        let Some(answered) = call.answered_at else {
            return;
        };
        let timer = self.0.timer.clone();
        let tick = move || {
            let elapsed = (ring_proto::Time::now().millis() - answered.millis()).max(0) as u64;
            timer.set_label(&widgets::format_duration(elapsed));
        };
        tick();
        let source = glib::timeout_add_seconds_local(1, move || {
            tick();
            glib::ControlFlow::Continue
        });
        self.0.timer_source.replace(Some(source));
    }

    /// The final state for a moment before returning home.
    pub fn show_ended(&self, call: &Call, me: &str) {
        if let Some(source) = self.0.timer_source.take() {
            source.remove();
        }
        self.0.state.borrow_mut().ended = true;
        let removed = call.state != CallState::Ended
            && (call.participants.iter()).any(|p| p.account.uuid == me && p.removed);
        let text = match (call.answered_at, call.ended_at) {
            _ if removed => "REMOVED FROM THE CALL".into(),
            (Some(start), Some(end)) => format!(
                "CALL ENDED · {}",
                widgets::format_duration((end.millis() - start.millis()).max(0) as u64)
            ),
            _ => {
                let invitation = call
                    .invitations
                    .iter()
                    .find(|i| i.from.uuid == me && i.to.uuid != me);
                match invitation.map(|i| (i.state, i.reason.clone())) {
                    Some((InvitationState::Declined, Some(reason))) if !reason.is_empty() => {
                        format!("DECLINED · {reason}")
                    }
                    Some((InvitationState::Declined, _)) => "DECLINED".into(),
                    Some((InvitationState::Busy, _)) => "BUSY".into(),
                    Some((InvitationState::Missed, _)) => "NO ANSWER".into(),
                    Some((InvitationState::Cancelled, _)) => "CANCELLED".into(),
                    _ => "CALL ENDED".into(),
                }
            }
        };
        self.0.status.set_label(&text);
        self.0.media_label.set_label("");
        self.0.recorded.set_visible(false);
        self.0.voicemail_note.set_visible(false);
        for tile in self.0.state.borrow().tiles.values() {
            tile.frame.remove_css_class("ringing");
            tile.frame.remove_css_class("speaking");
        }
        self.show_controls(false, false, false, false, false);
        self.set_asking(None);
        self.arrange();
    }

    /// The call carries on on another of this account's devices.
    pub fn show_moved(&self, device: &str) {
        self.0
            .status
            .set_label(&format!("MOVED TO {}", device.to_uppercase()));
    }

    pub fn set_media_state(&self, state: &MediaState) {
        if self.0.state.borrow().ended {
            return;
        }
        self.0.media_label.set_label(match state {
            MediaState::Connecting => "CONNECTING AUDIO…",
            MediaState::Connected => "",
            MediaState::Reconnecting => "RECONNECTING…",
            MediaState::Disconnected { .. } => "AUDIO DISCONNECTED",
        });
    }

    /// Shows the microphone as muted or not, without acting on it.
    pub fn set_muted(&self, muted: bool) {
        if self.0.mute.is_active() != muted {
            self.0.syncing.set(true);
            self.0.mute.set_active(muted);
            self.0.syncing.set(false);
        }
    }

    /// While the call waits for the recording notice, its microphone and camera are off and
    /// their controls cannot turn them on.
    pub fn set_held(&self, held: bool) {
        self.0.mute.set_sensitive(!held);
        self.0.mute.set_tooltip_text(Some(if held {
            "Your microphone stays off until you agree to the recording notice"
        } else {
            "Mute"
        }));
        self.0.camera.set_sensitive(!held);
        self.0.camera.set_tooltip_text(Some(if held {
            "Your camera stays off until you agree to the recording notice"
        } else if self.0.camera.is_active() {
            CAMERA_ON
        } else {
            CAMERA_OFF
        }));
        self.sync_share();
    }

    pub fn set_level(&self, level: f32) {
        self.0.level.set_value(level.clamp(0.0, 1.0) as f64);
    }

    fn uuid_for_identity(&self, identity: &str) -> Option<String> {
        let state = self.0.state.borrow();
        if state.local_identity.as_deref() == Some(identity) {
            return Some(state.me.clone());
        }
        state
            .call
            .as_ref()?
            .participants
            .iter()
            .find(|p| p.media_identity.as_deref() == Some(identity))
            .map(|p| p.account.uuid.clone())
    }

    /// A soft ring pulse around whoever is speaking.
    pub fn set_speaking(&self, identities: &[String]) {
        let speaking: Vec<String> = identities
            .iter()
            .filter_map(|id| self.uuid_for_identity(id))
            .collect();
        for (uuid, tile) in self.0.state.borrow().tiles.iter() {
            if speaking.contains(uuid) {
                tile.frame.add_css_class("speaking");
            } else {
                tile.frame.remove_css_class("speaking");
            }
        }
        self.0.stage.set_speaking(&speaking);
    }

    pub fn set_remote_muted(&self, identity: &str, muted: bool) {
        self.0
            .state
            .borrow_mut()
            .remote_muted
            .insert(identity.to_string(), muted);
        if let Some(uuid) = self.uuid_for_identity(identity) {
            if let Some(tile) = self.0.state.borrow().tiles.get(&uuid) {
                tile.muted.set_visible(muted);
            }
            self.0.stage.set_muted(&uuid, muted);
        }
    }

    // ---- video ------------------------------------------------------------------------------------

    /// Shows this device's camera as on or off, without acting on it.
    pub fn show_camera(&self, on: bool) {
        if self.0.camera.is_active() != on {
            self.0.syncing.set(true);
            self.0.camera.set_active(on);
            self.0.syncing.set(false);
        }
        let changed = {
            let mut state = self.0.state.borrow_mut();
            std::mem::replace(&mut state.own_camera, on) != on
        };
        if changed {
            if !on {
                self.0.self_view.clear();
            }
            self.arrange();
            self.sync_call_buttons();
        }
    }

    /// Shows this computer's screen as shared or not, without acting on it. `choosing`: the person
    /// is being asked what to share.
    pub fn show_sharing(&self, on: bool, choosing: bool) {
        self.0.syncing.set(true);
        self.0.share.set_active(on);
        self.0.syncing.set(false);
        self.0.choosing.set(choosing);
        self.sync_share();
        self.0.sharing.set_revealed(on);
        let changed = {
            let mut state = self.0.state.borrow_mut();
            std::mem::replace(&mut state.sharing, on) != on
        };
        if changed {
            self.arrange();
            self.sync_call_buttons();
        }
    }

    /// The Share control follows the recording notice, and the question what to share.
    fn sync_share(&self) {
        let held = !self.0.mute.is_sensitive();
        self.0.share.set_sensitive(!held && !self.0.choosing.get());
        self.0.share.set_tooltip_text(Some(if held {
            "Agree to the recording notice first"
        } else if self.0.share.is_active() {
            STOP_SHARING
        } else {
            SHARE
        }));
    }

    /// What someone shows: nothing, their camera (false) or their screen (true).
    pub fn set_remote_camera(&self, identity: &str, shows: Option<bool>) {
        {
            let mut state = self.0.state.borrow_mut();
            if state.local_identity.as_deref() == Some(identity) {
                return;
            }
            if let Some(screen) = shows {
                state.cameras.insert(identity.to_string(), screen);
            } else {
                state.cameras.remove(identity);
            }
        }
        self.arrange();
    }

    /// Joining a room starts with nobody's camera; the room says whose are on.
    pub fn forget_remote_cameras(&self) {
        self.0.state.borrow_mut().cameras.clear();
        self.arrange();
    }

    /// Whether any video shows, this device's own included, in a window that is open; or others
    /// look at this computer's screen.
    pub fn shows_video(&self) -> bool {
        let state = self.0.state.borrow();
        state.sharing
            || self.0.root.is_visible() && (state.own_camera || self.0.stage.root().get_visible())
    }

    /// The newest picture of someone (a LiveKit identity, or `frames::SELF`).
    pub fn draw(&self, who: &str, frame: Frame) {
        if who == frames::SELF {
            if self.0.state.borrow().own_camera {
                self.0.self_view.draw(frame);
            }
        } else if let Some(uuid) = self.uuid_for_identity(who) {
            self.0.stage.draw(&uuid, frame);
        }
    }

    /// The accounts whose camera is on, and whether it is their screen that shows. My other
    /// devices' cameras are not among them.
    fn cameras_of_others(&self) -> HashMap<String, bool> {
        let (identities, me) = {
            let state = self.0.state.borrow();
            (state.cameras.clone(), state.me.clone())
        };
        identities
            .iter()
            .filter_map(|(identity, screen)| Some((self.uuid_for_identity(identity)?, *screen)))
            .filter(|(uuid, _)| *uuid != me)
            .collect()
    }

    /// Chooses between the audio layout and the stage. The stage shows on the call while a
    /// camera is on; before it is answered only the self view joins the audio layout.
    fn arrange(&self) {
        let others = self.cameras_of_others();
        self.0.stage.set_cameras(&others);
        let (video, silicon, sharing, seen) = {
            let state = self.0.state.borrow();
            let call = state
                .call
                .as_ref()
                .filter(|call| !state.ended && call.state == CallState::Active);
            (
                call.is_some() && (state.own_camera || !others.is_empty()),
                call.is_some_and(|call| {
                    call.joined()
                        .any(|p| p.account.kind == AccountKind::Silicon)
                }),
                call.is_some() && state.sharing,
                state.silicons_see,
            )
        };

        self.0.talk.set_visible(!video);
        self.0.stage.root().set_visible(video);
        self.0
            .silicon_note
            .set_visible((video || sharing) && silicon);
        self.0.silicon_note.set_label(match (seen, sharing) {
            (true, true) => "Silicons on this call can see your screen.",
            (true, false) => "Silicons on this call can see your video.",
            (false, _) => "Silicons hear this call but don\u{2019}t see video.",
        });
        // One line over the video, so it keeps the height.
        self.0.status_line.set_orientation(if video {
            gtk::Orientation::Horizontal
        } else {
            gtk::Orientation::Vertical
        });
        self.0.status_line.set_spacing(if video { 16 } else { 4 });
        self.0.self_view.lie_over(if video {
            self.0.stage.root()
        } else {
            &self.0.middle
        });
        if let Some(app) = App::try_get() {
            app.keep_awake(self.shows_video());
        }
    }

    /// "Asking Shubham's Mac… Cancel", while another device is asked to take the call.
    pub fn set_asking(&self, device: Option<&str>) {
        if let Some(device) = device {
            self.0.asking.set_title(&format!("Asking {device}\u{2026}"));
        }
        self.0.asking.set_revealed(device.is_some());
    }
}

/// Whether every device has its own id. WebRTC's PulseAudio and ALSA modules report empty ids,
/// and then the only device Ring can open is the system default.
pub fn selectable(devices: &[AudioDevice]) -> bool {
    let ids: HashSet<&str> = devices.iter().map(|d| d.id.as_str()).collect();
    !devices.is_empty() && ids.len() == devices.len() && !ids.contains("")
}

/// WebRTC lists the default first as "default: <name>"; the system default row stands for it.
fn is_default_alias(device: &AudioDevice) -> bool {
    device.name.to_ascii_lowercase().starts_with("default")
}

fn default_name(devices: &[AudioDevice]) -> String {
    devices
        .iter()
        .find(|d| d.is_default)
        .map(|d| match d.name.split_once(": ") {
            Some((prefix, name)) if prefix.eq_ignore_ascii_case("default") => name.to_string(),
            _ => d.name.clone(),
        })
        .unwrap_or_else(|| "System default".to_string())
}

fn device_section(
    title: &str,
    devices: Vec<AudioDevice>,
    selected: Option<String>,
    input: bool,
) -> gtk::Box {
    let section = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let heading = widgets::pixel(title);
    heading.add_css_class("muted");
    heading.add_css_class("tiny");
    section.append(&heading);
    if !selectable(&devices) {
        section.append(&widgets::label(&default_name(&devices), &[]));
        return section;
    }
    let choose = move |id: Option<String>| {
        if input {
            App::get().set_input_device(id)
        } else {
            App::get().set_output_device(id)
        }
    };
    let default =
        gtk::CheckButton::with_label(&format!("System default ({})", default_name(&devices)));
    let current = selected.filter(|id| devices.iter().any(|d| &d.id == id && !is_default_alias(d)));
    default.set_active(current.is_none());
    default.connect_toggled(move |b| {
        if b.is_active() {
            choose(None);
        }
    });
    section.append(&default);
    for device in devices.into_iter().filter(|d| !is_default_alias(d)) {
        let check = gtk::CheckButton::with_label(&device.name);
        check.set_group(Some(&default));
        check.set_active(current.as_deref() == Some(device.id.as_str()));
        check.connect_toggled(move |b| {
            if b.is_active() {
                choose(Some(device.id.clone()));
            }
        });
        section.append(&check);
    }
    section
}

fn rebuild_device_menu(popover: &gtk::Popover) {
    let config = App::get().config();
    let (inputs, outputs) = {
        let _guard = runtime::enter();
        (media::input_devices(), media::output_devices())
    };
    let column = gtk::Box::new(gtk::Orientation::Vertical, 12);
    column.set_margin_top(6);
    column.set_margin_bottom(6);
    column.set_margin_start(6);
    column.set_margin_end(6);
    let mut fixed = false;
    for (title, devices, selected, input) in [
        ("Microphone", inputs, config.input_device, true),
        ("Speaker", outputs, config.output_device, false),
    ] {
        match devices {
            Ok(devices) => {
                fixed |= !selectable(&devices);
                column.append(&device_section(title, devices, selected, input));
            }
            Err(err) => column.append(&widgets::label(&format!("{title}: {err}"), &["muted"])),
        }
    }
    if let Some(section) = camera_section() {
        column.append(&section);
    }
    if fixed {
        let hint = widgets::label(
            "Ring uses your system\u{2019}s default microphone and speaker. Change them in your sound settings. Calls are recorded and transcribed.",
            &["muted"],
        );
        hint.set_max_width_chars(36);
        column.append(&hint);
    }
    popover.set_child(Some(&column));
}

/// Which camera to use, when this one is on and there are others.
fn camera_section() -> Option<gtk::Box> {
    let (name, names) = App::get().cameras()?;
    if names.len() < 2 {
        return None;
    }
    let section = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let heading = widgets::pixel("Camera");
    heading.add_css_class("muted");
    heading.add_css_class("tiny");
    section.append(&heading);
    let mut group: Option<gtk::CheckButton> = None;
    for camera in names {
        let check = gtk::CheckButton::with_label(&camera);
        check.set_group(group.as_ref());
        check.set_active(camera == name);
        check.connect_toggled(move |button| {
            if button.is_active() {
                App::get().choose_camera(camera.clone());
            }
        });
        section.append(&check);
        group.get_or_insert(check);
    }
    Some(section)
}

/// "Move call": the account's other devices, asked for each time it opens. The call stays here
/// until the chosen one takes it.
fn fill_move_menu(popover: &gtk::Popover) {
    let column = gtk::Box::new(gtk::Orientation::Vertical, 4);
    column.set_margin_top(6);
    column.set_margin_bottom(6);
    column.set_margin_start(6);
    column.set_margin_end(6);
    column.set_width_request(240);
    let spinner = gtk::Spinner::builder()
        .spinning(true)
        .margin_top(12)
        .margin_bottom(12)
        .build();
    column.append(&spinner);
    popover.set_child(Some(&column));
    let popover = popover.downgrade();
    glib::spawn_future_local(async move {
        let client = App::get().client();
        let devices = runtime::run(async move { client.devices().await }).await;
        column.remove(&spinner);
        let note = |text: &str| {
            let label = widgets::label(text, &["muted"]);
            label.set_max_width_chars(32);
            label
        };
        let mut devices = match devices {
            Ok(devices) => App::get().other_devices(devices),
            Err(err) => {
                column.append(&note(&widgets::error_text(&err)));
                return;
            }
        };
        if devices.is_empty() {
            column.append(&note(
                "You aren\u{2019}t signed in to Ring anywhere else. Sign in on another device to move calls to it.",
            ));
            return;
        }
        let heading = widgets::pixel("Move call to");
        heading.add_css_class("muted");
        heading.add_css_class("tiny");
        heading.set_margin_start(6);
        column.append(&heading);
        devices.sort_by_key(|device| !device.online);
        for device in devices {
            let button = device_button(&device);
            let popover = popover.clone();
            button.connect_clicked(move |_| {
                if let Some(popover) = popover.upgrade() {
                    popover.popdown();
                }
                App::get().offer_handoff(&device);
            });
            column.append(&button);
        }
    });
}

fn device_button(device: &Device) -> gtk::Button {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    row.set_margin_top(6);
    row.set_margin_bottom(6);
    row.append(&gtk::Image::from_icon_name(widgets::platform_icon(
        device.platform,
    )));
    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let name = widgets::label(&widgets::device_label(&widgets::device_ref(device)), &[]);
    text.append(&name);
    let seen = match device.last_seen_at.as_ref() {
        _ if device.online => "Online".to_string(),
        Some(seen) => format!("Seen {}", widgets::format_when(seen)),
        None => "Offline".to_string(),
    };
    let meta = widgets::pixel(&seen);
    meta.add_css_class("muted");
    meta.add_css_class("tiny");
    text.append(&meta);
    row.append(&text);
    let button = gtk::Button::builder().child(&row).build();
    button.add_css_class("flat");
    button
}
