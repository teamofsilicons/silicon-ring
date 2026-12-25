//! What a representative sees: the cameras people share with silicons, as one picture for
//! GPT-Live, which takes a single video track. With more than one camera on, each gets a tile,
//! and GPT-Live is told whose is where.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures_util::StreamExt;
use livekit::{
    prelude::*,
    track::TrackDimension,
    webrtc::{prelude::*, video_stream::native::NativeVideoStream},
};
use tokio::task::JoinHandle;

use crate::{
    room::shares_camera,
    roster::{Roster, carbon_account, describe},
};

/// How often GPT-Live gets a picture. It samples what it is sent; more would only cost.
pub const PICTURE_EVERY: Duration = Duration::from_millis(500);
/// A camera without a new frame for this long is not live any more.
const STALE: Duration = Duration::from_secs(5);
/// Who is where must stay the same this long before GPT-Live is told, so that switching between
/// a phone's cameras is not reported as one going off and another coming on.
const SETTLED: Duration = Duration::from_millis(1200);
/// The whole picture. A single camera fits it either way up.
const LONG: u32 = 1280;
const SHORT: u32 = 720;
/// Three rows of three; anyone beyond that is not shown.
const MAX_TILES: usize = 9;

type Latest = Arc<Mutex<Option<(BoxVideoFrame, Instant)>>>;

struct Camera {
    sid: TrackSid,
    identity: String,
    publication: RemoteTrackPublication,
    muted: bool,
    latest: Latest,
    reader: JoinHandle<()>,
    /// The size last asked of LiveKit.
    asked: Option<(u32, u32)>,
}

impl Drop for Camera {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

#[derive(Default)]
pub struct Sight {
    /// In the order they were turned on.
    cameras: Vec<Camera>,
    /// Accounts whose camera is on in an app that does not share it with silicons.
    unshared: Vec<String>,
    /// What GPT-Live was last told, and what it should be told once that has settled.
    told: String,
    next: Option<(String, Instant)>,
}

impl Sight {
    /// Follows the room's cameras.
    pub fn follow(&mut self, event: &RoomEvent) {
        match event {
            RoomEvent::TrackSubscribed {
                track: RemoteTrack::Video(track),
                publication,
                participant,
            } if shares_camera(participant) => {
                let latest = Latest::default();
                let reader = tokio::spawn(read(track.rtc_track(), latest.clone()));
                self.remove(&publication.sid());
                self.cameras.push(Camera {
                    sid: publication.sid(),
                    identity: participant.identity().to_string(),
                    publication: publication.clone(),
                    muted: publication.is_muted(),
                    latest,
                    reader,
                    asked: None,
                });
            }
            RoomEvent::TrackUnsubscribed { publication, .. }
            | RoomEvent::TrackUnpublished { publication, .. } => self.remove(&publication.sid()),
            RoomEvent::TrackMuted { publication, .. } => self.mute(&publication.sid(), true),
            RoomEvent::TrackUnmuted { publication, .. } => self.mute(&publication.sid(), false),
            RoomEvent::ParticipantDisconnected(participant) => {
                let identity = participant.identity();
                self.cameras.retain(|c| c.identity != identity.as_str());
            }
            _ => {}
        }
    }

    fn remove(&mut self, sid: &TrackSid) {
        self.cameras.retain(|c| c.sid != *sid);
    }

    fn mute(&mut self, sid: &TrackSid, muted: bool) {
        for camera in self.cameras.iter_mut().filter(|c| c.sid == *sid) {
            camera.muted = muted;
            // What it showed before must not come back with it.
            camera.latest.lock().unwrap().take();
        }
    }

    /// Notes whose cameras are on but not shared, so that GPT-Live can say why it can't see them.
    pub fn note_unshared(&mut self, room: &Room) {
        self.unshared = room
            .remote_participants()
            .into_values()
            .filter(|p| !shares_camera(p))
            .filter(|p| {
                p.track_publications()
                    .into_values()
                    .any(|t| t.kind() == TrackKind::Video && !t.is_muted())
            })
            .filter_map(|p| carbon_account(p.identity().as_str()).map(str::to_owned))
            .collect();
        self.unshared.sort();
    }

    /// The picture as it is now, or None when no camera is on.
    pub fn picture(&mut self, roster: &Roster) -> Option<I420Buffer> {
        let on: Vec<usize> = (0..self.cameras.len())
            .filter(|&i| {
                let camera = &self.cameras[i];
                let fresh = camera
                    .latest
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|(_, at)| at.elapsed() < STALE);
                // While a call moves between someone's devices, only the one carrying it counts.
                !camera.muted && fresh && roster.audible(&camera.identity)
            })
            .take(MAX_TILES)
            .collect();
        let names: Vec<String> = on
            .iter()
            .map(|&i| name(roster, &self.cameras[i].identity))
            .collect();
        let text = describe_view(&names, &self.unshared_names(roster));
        if self.next.as_ref().is_none_or(|(next, _)| *next != text) {
            self.next = Some((text, Instant::now()));
        }

        // One camera is worth its full size; tiles are at most half of it.
        let size = if on.len() > 1 {
            (640, 360)
        } else {
            (LONG, SHORT)
        };
        for &i in &on {
            let camera = &mut self.cameras[i];
            if camera.asked != Some(size) {
                camera.asked = Some(size);
                camera
                    .publication
                    .update_video_dimensions(TrackDimension(size.0, size.1));
            }
        }

        let frames = on.iter().filter_map(|&i| {
            let latest = self.cameras[i].latest.lock().unwrap();
            latest
                .as_ref()
                .map(|(frame, _)| (frame.buffer.to_i420(), frame.rotation))
        });
        compose(frames.collect())
    }

    fn unshared_names(&self, roster: &Roster) -> Vec<String> {
        self.unshared
            .iter()
            .map(|uuid| account_name(roster, uuid))
            .collect()
    }

    /// What to tell GPT-Live about the picture, once, when it has changed and settled.
    pub fn news(&mut self) -> Option<String> {
        let (next, since) = self.next.as_ref()?;
        if *next == self.told || since.elapsed() < SETTLED {
            return None;
        }
        self.told = next.clone();
        Some(match self.told.as_str() {
            "" => {
                "No camera is on any more. You see nothing now, and what you saw last may be out \
                   of date."
                    .to_owned()
            }
            text => text.to_owned(),
        })
    }

    /// A new GPT-Live session has not been told anything yet.
    pub fn forget_told(&mut self) {
        self.told.clear();
    }
}

async fn read(track: RtcVideoTrack, latest: Latest) {
    let mut frames = NativeVideoStream::new(track);
    while let Some(frame) = frames.next().await {
        *latest.lock().unwrap() = Some((frame, Instant::now()));
    }
}

fn name(roster: &Roster, identity: &str) -> String {
    match carbon_account(identity) {
        Some(uuid) => account_name(roster, uuid),
        None => "someone".to_owned(),
    }
}

fn account_name(roster: &Roster, uuid: &str) -> String {
    roster
        .members()
        .find(|m| m.uuid == uuid)
        .map_or("someone".to_owned(), |m| {
            describe(m.display_name.as_deref(), &m.id)
        })
}

/// Columns and rows for `n` cameras.
fn grid(n: usize) -> (usize, usize) {
    match n {
        0 | 1 => (1, 1),
        2 => (2, 1),
        3 | 4 => (2, 2),
        5 | 6 => (3, 2),
        _ => (3, 3),
    }
}

/// Where tile `i` of `n` is, in words.
fn place(i: usize, n: usize) -> String {
    let (columns, rows) = grid(n);
    let column = match (columns, i % columns) {
        (2, 0) | (3, 0) => "left",
        (3, 1) => "center",
        _ => "right",
    };
    let row = match (rows, i / columns) {
        (1, _) => return column.to_owned(),
        (_, 0) => "top",
        (3, 1) => "middle",
        _ => "bottom",
    };
    format!("{row} {column}")
}

fn describe_view(names: &[String], unshared: &[String]) -> String {
    let mut text = match names {
        [] => String::new(),
        [one] => format!("You now see live video from one camera: {one}."),
        many => {
            let tiles: Vec<_> = many
                .iter()
                .enumerate()
                .map(|(i, name)| format!("{}: {name}", place(i, many.len())))
                .collect();
            format!(
                "You now see live video from {} cameras, one picture with a tile for each. {}.",
                many.len(),
                tiles.join("; ")
            )
        }
    };
    if !unshared.is_empty() {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&format!(
            "The camera of {} is on for the others, but the app they are using does not show it to \
             you. If they ask why you can't see them, say so, and that the newest version of Ring does.",
            unshared.join(" or ")
        ));
    }
    text
}

/// One upright picture of `frames`: a single one at its own shape, more as tiles.
fn compose(mut frames: Vec<(I420Buffer, VideoRotation)>) -> Option<I420Buffer> {
    if frames.len() <= 1 {
        let (frame, rotation) = frames.pop()?;
        let (width, height) = upright(&frame, rotation);
        let bounds = if height > width {
            (SHORT, LONG)
        } else {
            (LONG, SHORT)
        };
        let (w, h) = fit((width, height), bounds, false);
        return Some(scaled(frame, rotation, w, h));
    }
    let n = frames.len();
    let (columns, rows) = grid(n);
    let (tile_w, tile_h) = ((LONG / columns as u32) & !1, (SHORT / rows as u32) & !1);
    let mut picture = I420Buffer::new_black(LONG, SHORT);
    for (i, (frame, rotation)) in frames.into_iter().enumerate() {
        let (w, h) = fit(upright(&frame, rotation), (tile_w, tile_h), true);
        let x = (i % columns) as u32 * tile_w + (((tile_w - w) / 2) & !1);
        let y = (i / columns) as u32 * tile_h + (((tile_h - h) / 2) & !1);
        blit(&mut picture, &scaled(frame, rotation, w, h), x, y);
    }
    Some(picture)
}

fn turned(rotation: VideoRotation) -> bool {
    matches!(
        rotation,
        VideoRotation::VideoRotation90 | VideoRotation::VideoRotation270
    )
}

/// The frame's size once it is the right way up.
fn upright(frame: &I420Buffer, rotation: VideoRotation) -> (u32, u32) {
    if turned(rotation) {
        (frame.height(), frame.width())
    } else {
        (frame.width(), frame.height())
    }
}

/// The largest even size with the shape of `size` inside `bounds`; `enlarge` allows more than it
/// has.
fn fit(size: (u32, u32), bounds: (u32, u32), enlarge: bool) -> (u32, u32) {
    let (w, h) = (size.0.max(1) as f64, size.1.max(1) as f64);
    let mut scale = (bounds.0 as f64 / w).min(bounds.1 as f64 / h);
    if !enlarge {
        scale = scale.min(1.0);
    }
    let even = |v: f64, max: u32| ((v * scale).round() as u32 & !1).clamp(2, max);
    (even(w, bounds.0), even(h, bounds.1))
}

/// `frame` the right way up at `w`×`h` (both even).
fn scaled(mut frame: I420Buffer, rotation: VideoRotation, w: u32, h: u32) -> I420Buffer {
    let (sw, sh) = if turned(rotation) { (h, w) } else { (w, h) };
    if (frame.width(), frame.height()) != (sw, sh) {
        frame = frame.scale(sw as i32, sh as i32);
    }
    if rotation == VideoRotation::VideoRotation0 {
        return frame;
    }
    let mut out = I420Buffer::new(w, h);
    let from = frame.strides();
    let to = out.strides();
    let (sy, su, sv) = frame.data();
    let (dy, du, dv) = out.data_mut();
    for (src, stride, dst, pitch, half) in [
        (sy, from.0, dy, to.0, 1),
        (su, from.1, du, to.1, 2),
        (sv, from.2, dv, to.2, 2),
    ] {
        let (w, h) = ((w / half) as usize, (h / half) as usize);
        for y in 0..h {
            for x in 0..w {
                // Clockwise by the rotation, as WebRTC defines it.
                let (sx, sy) = match rotation {
                    VideoRotation::VideoRotation90 => (y, w - 1 - x),
                    VideoRotation::VideoRotation180 => (w - 1 - x, h - 1 - y),
                    _ => (h - 1 - y, x),
                };
                dst[y * pitch as usize + x] = src[sy * stride as usize + sx];
            }
        }
    }
    out
}

/// Copies `src` into `dst` at the even position (`x`, `y`).
fn blit(dst: &mut I420Buffer, src: &I420Buffer, x: u32, y: u32) {
    let (w, h) = (src.width(), src.height());
    let from = src.strides();
    let to = dst.strides();
    let (sy, su, sv) = src.data();
    let (dy, du, dv) = dst.data_mut();
    for (src, stride, dst, pitch, half) in [
        (sy, from.0, dy, to.0, 1),
        (su, from.1, du, to.1, 2),
        (sv, from.2, dv, to.2, 2),
    ] {
        let (x, y) = ((x / half) as usize, (y / half) as usize);
        let (w, h) = ((w / half) as usize, (h / half) as usize);
        for row in 0..h {
            let at = (y + row) * pitch as usize + x;
            let line = row * stride as usize;
            dst[at..at + w].copy_from_slice(&src[line..line + w]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Left half dark, right half bright.
    fn halves(w: u32, h: u32) -> I420Buffer {
        let mut frame = I420Buffer::new_black(w, h);
        let stride = frame.strides().0 as usize;
        let (y, _, _) = frame.data_mut();
        for row in 0..h as usize {
            for column in 0..w as usize {
                y[row * stride + column] = if column < w as usize / 2 { 20 } else { 220 };
            }
        }
        frame
    }

    fn luma(frame: &I420Buffer, x: u32, y: u32) -> u8 {
        frame.data().0[(y * frame.strides().0 + x) as usize]
    }

    #[test]
    fn places_have_names() {
        assert_eq!([place(0, 2), place(1, 2)], ["left", "right"]);
        assert_eq!([place(1, 3), place(2, 3)], ["top right", "bottom left"]);
        assert_eq!(
            [place(4, 9), place(8, 9)],
            ["middle center", "bottom right"]
        );
        assert_eq!([place(1, 5), place(3, 5)], ["top center", "bottom left"]);
    }

    #[test]
    fn a_picture_is_upright() {
        // Turned a quarter clockwise, the left half ends up on top.
        let up = compose(vec![(halves(640, 360), VideoRotation::VideoRotation90)]).unwrap();
        assert_eq!((up.width(), up.height()), (360, 640));
        assert_eq!((luma(&up, 180, 10), luma(&up, 180, 630)), (20, 220));
        let over = compose(vec![(halves(640, 360), VideoRotation::VideoRotation180)]).unwrap();
        assert_eq!((luma(&over, 10, 180), luma(&over, 630, 180)), (220, 20));
        let back = compose(vec![(halves(640, 360), VideoRotation::VideoRotation270)]).unwrap();
        assert_eq!((luma(&back, 180, 10), luma(&back, 180, 630)), (220, 20));
    }

    #[test]
    fn tiles_keep_their_shape_and_place() {
        let two = compose(vec![
            (halves(640, 360), VideoRotation::VideoRotation0),
            (halves(360, 640), VideoRotation::VideoRotation0),
        ])
        .unwrap();
        assert_eq!((two.width(), two.height()), (1280, 720));
        // The wide one fills its half's width, with black above it.
        assert_eq!((luma(&two, 10, 360), luma(&two, 630, 360)), (20, 220));
        assert!(luma(&two, 320, 20) <= 16);
        // The tall one fills its half's height.
        assert_eq!(
            (luma(&two, 960 - 100, 10), luma(&two, 960 + 100, 710)),
            (20, 220)
        );
        for n in 2..=9 {
            let frames = (0..n).map(|_| (halves(320, 240), VideoRotation::VideoRotation90));
            assert!(compose(frames.collect()).is_some());
        }
        assert!(compose(Vec::new()).is_none());
    }

    #[test]
    fn a_small_picture_is_not_blown_up() {
        assert_eq!(fit((320, 180), (1280, 720), false), (320, 180));
        assert_eq!(fit((1920, 1080), (1280, 720), false), (1280, 720));
        assert_eq!(fit((301, 201), (640, 360), true), (538, 360));
    }

    #[test]
    fn the_view_is_described() {
        let names = ["Alice (c:alice)".to_owned(), "Bob (c:bob)".to_owned()];
        assert_eq!(describe_view(&[], &[]), "");
        assert_eq!(
            describe_view(&names[..1], &[]),
            "You now see live video from one camera: Alice (c:alice)."
        );
        assert!(describe_view(&names, &[]).ends_with("left: Alice (c:alice); right: Bob (c:bob)."));
        assert!(describe_view(&[], &names[1..]).starts_with("The camera of Bob (c:bob) is on"));
    }
}
