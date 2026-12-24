//! Camera pictures on their way from the media threads to the screen.
//!
//! LiveKit and GStreamer deliver pictures on their own threads, up to 30 a second for each
//! camera. Only the newest picture of each person waits here, so a main loop that falls behind
//! skips pictures instead of queueing them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use gtk::{gdk, glib};
use ring_core::video::Frame;

/// Whose picture this computer's own camera is. LiveKit identities are never empty.
pub const SELF: &str = "";

pub struct Frames {
    latest: Mutex<HashMap<String, Frame>>,
    wake: async_channel::Sender<()>,
}

impl Frames {
    /// The board, and the receiver that wakes the main loop when a picture waits on it.
    pub fn new() -> (Arc<Frames>, async_channel::Receiver<()>) {
        let (wake, woken) = async_channel::bounded(1);
        let frames = Frames {
            latest: Mutex::default(),
            wake,
        };
        (Arc::new(frames), woken)
    }

    /// Leaves the newest picture of `who` (a LiveKit identity, or [`SELF`]). Any thread.
    pub fn put(&self, who: &str, frame: Frame) {
        self.latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(who.to_string(), frame);
        // Full means the main loop is already on its way.
        let _ = self.wake.try_send(());
    }

    /// Every picture that waits, once.
    pub fn take(&self) -> HashMap<String, Frame> {
        std::mem::take(&mut *self.latest.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// The picture as a texture, without copying it. Camera pictures are opaque, so they are
/// already premultiplied, which is what GTK draws without converting.
pub fn texture(frame: Frame) -> gdk::MemoryTexture {
    let (width, height) = (frame.width as i32, frame.height as i32);
    let stride = frame.width as usize * 4;
    gdk::MemoryTexture::new(
        width,
        height,
        gdk::MemoryFormat::B8g8r8a8Premultiplied,
        &glib::Bytes::from_owned(frame.bgra),
        stride,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(value: u8) -> Frame {
        Frame {
            width: 1,
            height: 1,
            bgra: vec![value; 4],
        }
    }

    #[test]
    fn only_the_newest_picture_of_each_person_waits() {
        let (frames, woken) = Frames::new();
        frames.put("a", frame(1));
        frames.put("b", frame(2));
        frames.put("a", frame(3));
        assert!(woken.try_recv().is_ok());
        assert!(woken.try_recv().is_err());
        let taken = frames.take();
        assert_eq!(taken["a"], frame(3));
        assert_eq!(taken["b"], frame(2));
        assert!(frames.take().is_empty());
        frames.put("a", frame(4));
        assert!(woken.try_recv().is_ok());
    }
}
