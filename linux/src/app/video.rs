//! This computer's camera on a call, and everyone's pictures on the call screen.
//!
//! `ActiveCall.camera` is what the person asked for. `sync_camera` brings the camera and its
//! publication in line with that, one step at a time, whenever something that matters changes:
//! the switch, the call, the media connection, the recording notice or the window.

use ring_proto::{Account, AccountKind};

use super::*;

use crate::camera::{self, CameraError, Signal};
use crate::frames::SELF;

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

    /// The camera control.
    pub fn set_camera(&self, on: bool) {
        if let Some(active) = self.0.active.borrow_mut().as_mut() {
            active.camera = on;
        }
        self.sync_camera();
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
        self.sync_camera();
    }

    /// The camera should be on now: asked for, on a live call that has agreed to the recording
    /// notice, and in a window that shows it is on.
    fn camera_wanted(&self) -> bool {
        self.0.active.borrow().as_ref().is_some_and(|active| {
            active.camera
                && !active.held
                && matches!(active.call.state, CallState::Ringing | CallState::Active)
        }) && self.window().window.is_visible()
    }

    /// Brings the camera in line with what is wanted now.
    pub fn sync_camera(&self) {
        // Off is off at once, whatever the camera is in the middle of.
        let wanted = self.camera_wanted();
        if !wanted {
            self.close_camera();
        }
        self.window().call.show_camera(wanted);
        if self.0.camera_busy.replace(true) {
            return;
        }
        let app = self.clone();
        glib::spawn_future_local(async move {
            while app.step_camera().await {}
            app.0.camera_busy.set(false);
        });
    }

    fn close_camera(&self) {
        self.0.camera.replace(None);
    }

    /// Takes the next step towards what is wanted; false when there is none.
    async fn step_camera(&self) -> bool {
        let wanted = self.camera_wanted();
        let connected = self.0.media.borrow().is_some();
        let generation = self.0.media_generation.get();
        let published = self.0.camera_in.get() == Some(generation);
        let size = self.0.camera.borrow().as_ref().map(Camera::size);
        match size {
            None if published => {
                // Off for everyone, also when another camera takes its place right after.
                self.0.camera_in.set(None);
                let stop = self.0.media.borrow().as_ref().map(CallMedia::stop_camera);
                if let Some(stop) = stop {
                    runtime::run(stop).await;
                }
                true
            }
            None if wanted && connected => {
                self.open_camera().await;
                true
            }
            Some((width, height)) if wanted && connected && !published => {
                let start = self
                    .0
                    .media
                    .borrow()
                    .as_ref()
                    .map(|media| media.start_camera(width, height));
                let Some(start) = start else { return false };
                self.0.camera_in.set(Some(generation));
                match runtime::run(start).await {
                    Ok(feed) => match self.0.camera.borrow().as_ref() {
                        Some(camera) if self.0.camera_in.get() == Some(generation) => {
                            camera.send_to(feed);
                        }
                        _ => feed.stop(),
                    },
                    // The call left this room meanwhile; the next one gets the camera.
                    Err(_) if self.0.camera_in.get() != Some(generation) => {}
                    Err(err) => {
                        tracing::warn!("publishing the camera failed: {err}");
                        self.0.camera_in.set(None);
                        self.camera_failed("Couldn\u{2019}t turn on the camera for this call.");
                    }
                }
                true
            }
            _ => false,
        }
    }

    async fn open_camera(&self) {
        let choice = self.0.config.borrow().camera.clone();
        let frames = self.0.frames.clone();
        let opened = runtime::run(async move { camera::open(choice, frames).await }).await;
        match opened {
            Ok((camera, signals)) => {
                // Turned off again before it came on, it closes right here.
                if !self.camera_wanted() {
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
                if self.camera_wanted() {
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
