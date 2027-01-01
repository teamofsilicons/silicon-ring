//! What this computer sends of itself on a call, its camera or its screen, and everyone's pictures
//! on the call screen.
//!
//! `ActiveCall.camera` and `ActiveCall.sharing` are what the person asked for, one of them at a
//! time. `sync_video` brings the camera, the screen and their publication in line with that, one
//! step at a time, whenever something that matters changes: the switch, the call, the media
//! connection, the recording notice or the window.

use ring_proto::{Account, AccountKind};

use super::*;

use crate::camera::{self, CameraError, Signal};
use crate::frames::SELF;
use crate::screen::{self, Screen, ShareError, Source};
use crate::ui::share;

/// What a person shows of themselves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    Camera,
    Screen,
}

/// The camera or screen a media connection has: both by number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Sent {
    connection: u64,
    source: u64,
}

impl App {
    /// The server lets carbons turn a camera on.
    pub fn has_video(&self) -> bool {
        self.server_has(features::VIDEO)
    }

    /// A video call can be placed to `account`: any carbon, and a silicon when silicons see video.
    pub fn offers_video(&self, account: &Account) -> bool {
        self.has_video()
            && (account.kind == AccountKind::Carbon || self.server_has(features::SILICON_VIDEO))
    }

    /// The camera control. A camera takes the place of a shared screen.
    pub fn set_camera(&self, on: bool) {
        if let Some(active) = self.0.active.borrow_mut().as_mut() {
            active.camera = on;
            active.sharing &= !on;
        }
        self.sync_video();
    }

    /// The Share control: what is shared ends, or the person chooses what to share.
    pub fn toggle_sharing(&self) {
        if self.sharing() {
            self.stop_sharing();
        } else {
            self.share_screen();
        }
    }

    pub fn sharing(&self) -> bool {
        self.0.active.borrow().as_ref().is_some_and(|a| a.sharing)
    }

    pub fn stop_sharing(&self) {
        if let Some(active) = self.0.active.borrow_mut().as_mut() {
            active.sharing = false;
        }
        self.sync_video();
    }

    /// The call this device is on can take its screen now.
    fn can_share(&self, ringid: &str) -> bool {
        self.server_has(features::SCREEN_SHARE)
            && self.0.media.borrow().is_some()
            && self.0.active.borrow().as_ref().is_some_and(|active| {
                active.call.ringid == ringid
                    && active.call.state == CallState::Active
                    && !active.held
            })
    }

    /// Asks the person what to share, and shares it in place of their camera.
    fn share_screen(&self) {
        let ringid = self.active_ringid().filter(|id| self.can_share(id));
        let Some(ringid) = ringid.filter(|_| !self.0.choosing_screen.get()) else {
            // The control goes back to what is so.
            return self.sync_video();
        };
        self.0.choosing_screen.set(true);
        self.sync_video();
        let app = self.clone();
        glib::spawn_future_local(async move {
            let opened = match app.choose_screen().await {
                Ok(source) => runtime::run(screen::open(source)).await,
                Err(err) => Err(err),
            };
            app.0.choosing_screen.set(false);
            match opened {
                // Nobody is there to see it any more: it closes right here.
                Ok(_) if !app.can_share(&ringid) => {}
                Ok((screen, ended)) => app.begin_sharing(screen, ended),
                Err(err) => {
                    if let Some(why) = err.message() {
                        app.toast(why);
                    }
                }
            }
            app.sync_video();
        });
    }

    async fn choose_screen(&self) -> Result<Source, ShareError> {
        if let Some(source) = runtime::run(screen::ask_desktop()).await? {
            return Ok(source);
        }
        if share::on_x11() && runtime::run(screen::captures_x11()).await {
            let chosen = share::ask(&self.window().window).await;
            return chosen.map(Source::Monitor).ok_or(ShareError::Cancelled);
        }
        Err(ShareError::Unsupported)
    }

    fn begin_sharing(&self, screen: Screen, ended: async_channel::Receiver<()>) {
        let serial = screen.serial();
        self.0.screen.replace(Some(screen));
        if let Some(active) = self.0.active.borrow_mut().as_mut() {
            active.sharing = true;
            active.camera = false;
        }
        let app = self.clone();
        glib::spawn_future_local(async move {
            // The channel closes when the screen does.
            while ended.recv().await.is_ok() {
                let current = app.0.screen.borrow().as_ref().map(Screen::serial);
                if current == Some(serial) {
                    app.stop_sharing();
                    app.toast("Your screen is no longer shared.");
                }
            }
        });
    }

    /// The camera that is on, and every one there is to choose from.
    pub fn cameras(&self) -> Option<(String, Vec<String>)> {
        self.0
            .camera
            .borrow()
            .as_ref()
            .map(|camera| (camera.name().to_string(), camera.names().to_vec()))
    }

    /// Changes to another camera, now and for later calls.
    pub fn choose_camera(&self, name: String) {
        let same = self
            .0
            .camera
            .borrow()
            .as_ref()
            .is_some_and(|camera| camera.name() == name);
        if same {
            return;
        }
        self.update_config(|c| c.camera = Some(name));
        self.close_camera();
        self.sync_video();
    }

    /// What should show of this person now: what they asked for, on a live call that has agreed to
    /// the recording notice. Their camera is only on in a window that shows it is; a screen goes
    /// on being shared from behind.
    fn wanted(&self) -> Option<Shown> {
        let active = self.0.active.borrow();
        let active = active.as_ref().filter(|active| !active.held)?;
        let state = active.call.state;
        if active.sharing && state == CallState::Active {
            return Some(Shown::Screen);
        }
        let live = matches!(state, CallState::Ringing | CallState::Active);
        (active.camera && live && self.window().window.is_visible()).then_some(Shown::Camera)
    }

    /// Brings the camera and the screen in line with what is wanted now.
    pub fn sync_video(&self) {
        // Off is off at once, whatever they are in the middle of.
        let wanted = self.wanted();
        if wanted != Some(Shown::Camera) {
            self.close_camera();
        }
        if wanted != Some(Shown::Screen) {
            self.0.screen.replace(None);
        }
        let call = self.window().call;
        call.show_camera(wanted == Some(Shown::Camera));
        call.show_sharing(wanted == Some(Shown::Screen), self.0.choosing_screen.get());
        if self.0.video_busy.replace(true) {
            return;
        }
        let app = self.clone();
        glib::spawn_future_local(async move {
            while app.step_video().await {}
            app.0.video_busy.set(false);
        });
    }

    fn close_camera(&self) {
        self.0.camera.replace(None);
    }

    /// The camera or screen that is on here, by number, with its size.
    fn source(&self) -> Option<(Shown, u64, (u32, u32))> {
        let screen = self.0.screen.borrow();
        let screen = (screen.as_ref()).map(|s| (Shown::Screen, s.serial(), s.size()));
        let camera = self.0.camera.borrow();
        let camera = (camera.as_ref()).map(|c| (Shown::Camera, c.serial(), c.size()));
        screen.or(camera)
    }

    /// Takes the next step towards what is wanted; false when there is none.
    async fn step_video(&self) -> bool {
        let wanted = self.wanted();
        let connected = self.0.media.borrow().is_some();
        let connection = self.0.media_generation.get();
        let sent = self.0.sent.get().filter(|s| s.connection == connection);
        match self.source() {
            None if sent.is_some() => {
                // Off for everyone, also when another camera takes its place right after.
                self.0.sent.set(None);
                let stop = self.0.media.borrow().as_ref().map(CallMedia::stop_video);
                if let Some(stop) = stop {
                    runtime::run(stop).await;
                }
                true
            }
            None if wanted == Some(Shown::Camera) && connected => {
                self.open_camera().await;
                true
            }
            Some((shown, source, size)) if connected && sent.map(|s| s.source) != Some(source) => {
                self.send(shown, Sent { connection, source }, size).await;
                true
            }
            _ => false,
        }
    }

    /// Publishes the camera or screen that is on, in place of what the call had.
    async fn send(&self, shown: Shown, this: Sent, (width, height): (u32, u32)) {
        self.0.sent.set(Some(this));
        let started = match shown {
            Shown::Camera => {
                let start = (self.0.media.borrow().as_ref()).map(|m| m.start_camera(width, height));
                let Some(start) = start else { return };
                runtime::run(start).await
            }
            Shown::Screen => {
                let start = (self.0.media.borrow().as_ref()).map(|m| m.start_screen(width, height));
                let Some(start) = start else { return };
                runtime::run(start).await
            }
        };
        let current = self.0.sent.get() == Some(this);
        match started {
            Ok(feed) => {
                let screen = self.0.screen.borrow();
                let camera = self.0.camera.borrow();
                match (shown, screen.as_ref(), camera.as_ref()) {
                    (Shown::Screen, Some(screen), _)
                        if current && screen.serial() == this.source =>
                    {
                        screen.send_to(feed)
                    }
                    (Shown::Camera, _, Some(camera))
                        if current && camera.serial() == this.source =>
                    {
                        camera.send_to(feed)
                    }
                    _ => feed.stop(),
                }
            }
            // The call left this room meanwhile; the next one gets it.
            Err(_) if !current => {}
            Err(err) => {
                tracing::warn!("publishing the camera or screen failed: {err}");
                self.0.sent.set(None);
                match shown {
                    Shown::Camera => {
                        self.camera_failed("Couldn\u{2019}t turn on the camera for this call.")
                    }
                    Shown::Screen => {
                        self.stop_sharing();
                        self.toast("Ring couldn\u{2019}t share your screen.");
                    }
                }
            }
        }
    }

    async fn open_camera(&self) {
        let choice = self.0.config.borrow().camera.clone();
        let frames = self.0.frames.clone();
        let opened = runtime::run(async move { camera::open(choice, frames).await }).await;
        match opened {
            Ok((camera, signals)) => {
                // Turned off again before it came on, it closes right here.
                if self.wanted() != Some(Shown::Camera) {
                    return;
                }
                let serial = camera.serial();
                self.0.camera.replace(Some(camera));
                let app = self.clone();
                glib::spawn_future_local(async move {
                    // The channel closes when the camera does.
                    while let Ok(signal) = signals.recv().await {
                        let current = app.0.camera.borrow().as_ref().map(Camera::serial);
                        if matches!(signal, Signal::Stopped(_)) && current == Some(serial) {
                            app.camera_failed("The camera stopped.");
                        }
                    }
                });
            }
            Err(err) => {
                if self.wanted() == Some(Shown::Camera) {
                    self.camera_failed(CameraError::message(err));
                }
            }
        }
    }

    /// The call goes on without the camera, and the person hears why.
    fn camera_failed(&self, why: &str) {
        self.set_camera(false);
        self.toast(why);
    }

    /// Draws pictures as they come, the newest of each person, while there is a window to see.
    pub(super) fn draw_pictures(&self, pictures: async_channel::Receiver<()>) {
        let app = self.clone();
        glib::spawn_future_local(async move {
            while pictures.recv().await.is_ok() {
                let waiting = app.0.frames.take();
                let window = app.window();
                if !window.window.is_visible() {
                    continue;
                }
                for (who, frame) in waiting {
                    // A self view that comes late belongs to a camera that is off.
                    if who == SELF && app.0.camera.borrow().is_none() {
                        continue;
                    }
                    window.call.draw(&who, frame);
                }
            }
        });
    }

    /// Keeps the screen on while any video shows.
    pub fn keep_awake(&self, video: bool) {
        let gtk = &self.0.gtk;
        match (video, self.0.awake.get()) {
            (true, None) => {
                let window = self.window().window;
                let cookie = gtk.inhibit(
                    Some(&window),
                    gtk::ApplicationInhibitFlags::IDLE,
                    Some("On a video call"),
                );
                // 0 is a desktop that cannot.
                self.0.awake.set((cookie != 0).then_some(cookie));
            }
            (false, Some(cookie)) => {
                gtk.uninhibit(cookie);
                self.0.awake.set(None);
            }
            _ => {}
        }
    }
}
