//! Call video (feature `media`): one camera or shared screen published, every remote one delivered
//! as ready-to-draw frames.
//!
//! The app owns the capture and the drawing, because both belong to the platform (GStreamer and
//! GTK on Linux, MediaCapture, Windows.Graphics.Capture and WinUI on Windows). This module owns
//! everything between: the LiveKit publication, colour conversion, rotation, the size and pace of
//! a shared screen, and how much each remote camera costs.
//!
//! - Receiving: pass a [`FrameSink`] in [`crate::media::MediaOptions::frames`]. It gets upright
//!   BGRA frames, and [`crate::media::MediaEvent::Camera`] says whose camera is on, or who shares
//!   their screen. Somebody who does both is seen by their screen.
//! - Sending: [`crate::media::CallMedia::start_camera`] publishes a camera, and
//!   [`crate::media::CallMedia::start_screen`] the screen in its place. Both return the
//!   [`CameraFeed`] the app pushes frames into.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use livekit::options::{TrackPublishOptions, VideoCodec, VideoEncoding, VideoPreset};
use livekit::prelude::*;
use livekit::track::VideoQuality;
use livekit::webrtc::native::yuv_helper;
use livekit::webrtc::prelude::{
    I420Buffer, NV12Buffer, RtcVideoSource, VideoBuffer, VideoFormatType, VideoFrame as RtcFrame,
    VideoResolution, VideoRotation,
};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_stream::native::NativeVideoStream;
use tokio::task::JoinHandle;

use crate::{Error, Result};

/// Largest camera frame Ring sends. Capture at this size or smaller.
pub const MAX_WIDTH: u32 = 1280;
pub const MAX_HEIGHT: u32 = 720;
pub const MAX_FPS: u32 = 30;

/// Largest picture of a shared screen Ring sends, either way up. A larger one is scaled down here,
/// so capture at whatever size the screen has.
pub const SCREEN_MAX_WIDTH: u32 = 1920;
pub const SCREEN_MAX_HEIGHT: u32 = 1080;
/// Text does not need more, and it leaves the bits for sharpness. Push no more than this.
pub const SCREEN_MAX_FPS: u32 = 15;
/// Bits a second for a shared screen, and for the smaller copy of it (at 1280x720).
const SCREEN_BITRATE: u64 = 2_500_000;
const SCREEN_COPY_BITRATE: u64 = 1_500_000;
/// Screens are captured when something on them changes. After this long without a picture the last
/// one goes out again: a silicon looks at the newest picture, and whoever joins sees it at once.
const STILL: Duration = Duration::from_millis(900);

/// One frame of a remote camera, upright and tightly packed (`width * 4` bytes a row).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// Blue, green, red, alpha (always 255). This is `B8G8R8A8` for GTK, WinUI and Direct3D.
    pub bgra: Vec<u8>,
}

/// Receives remote camera frames with the identity they came from
/// (`Participant.media_identity`). Called on a background thread, in order for each camera. Take
/// the frame and return: while the sink is busy, newer frames replace the one waiting.
pub type FrameSink = Arc<dyn Fn(&str, Frame) + Send + Sync>;

/// Pixel layout of a frame pushed into a [`CameraFeed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// Three planes: Y, then U and V at half width and height.
    I420,
    /// Two planes: Y, then interleaved UV at half height.
    Nv12,
    /// One plane: blue, green, red and a byte that is not looked at.
    Bgra,
}

/// A picture of the camera or the screen, owned by the caller.
#[derive(Clone, Copy, Debug)]
pub struct CameraFrame<'a> {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    /// The planes, top row first, each with its stride in bytes: Y, U, V for I420; Y, UV for
    /// NV12; the pixels for BGRA.
    pub planes: &'a [(&'a [u8], usize)],
}

/// The published camera or shared screen. Clones push into the same one; [`CameraFeed::stop`] or
/// [`crate::media::CallMedia::stop_video`] turns it off.
#[derive(Clone)]
pub struct CameraFeed {
    source: NativeVideoSource,
    live: Arc<AtomicBool>,
    started: Instant,
    /// Set for a screen.
    screen: Option<Arc<Screen>>,
}

/// The last picture of a shared screen, to send again while nothing on it changes.
#[derive(Default)]
struct Screen {
    last: Mutex<Option<Sent>>,
}

/// A picture, and when it went out.
type Sent = (RtcFrame<Box<dyn VideoBuffer>>, Instant);

impl CameraFeed {
    /// Sends one frame. Returns whether the camera or screen is still on; stop capturing when it
    /// is not.
    pub fn push(&self, frame: &CameraFrame<'_>) -> Result<bool> {
        if !self.live.load(Ordering::Acquire) {
            return Ok(false);
        }
        // A camera is captured at the size it was announced with.
        let size = if self.screen.is_some() {
            screen_size(frame.width, frame.height)
        } else {
            (frame.width, frame.height)
        };
        let scaled = size != (frame.width, frame.height);
        let (width, height) = (size.0 as i32, size.1 as i32);
        match frame.format {
            PixelFormat::I420 => {
                let [y, u, v] = planes(frame)?;
                let mut buffer = I420Buffer::new(frame.width, frame.height);
                let (stride_y, stride_u, stride_v) = buffer.strides();
                let (width_y, half) = (frame.width as usize, frame.width.div_ceil(2) as usize);
                let (dst_y, dst_u, dst_v) = buffer.data_mut();
                copy_plane(y, dst_y, stride_y as usize, width_y, frame.height as usize)?;
                let rows = frame.height.div_ceil(2) as usize;
                copy_plane(u, dst_u, stride_u as usize, half, rows)?;
                copy_plane(v, dst_v, stride_v as usize, half, rows)?;
                if scaled {
                    buffer = buffer.scale(width, height);
                }
                self.capture(buffer);
            }
            PixelFormat::Nv12 => {
                let [y, uv] = planes(frame)?;
                let mut buffer = NV12Buffer::new(frame.width, frame.height);
                let (stride_y, stride_uv) = buffer.strides();
                let width_y = frame.width as usize;
                let (dst_y, dst_uv) = buffer.data_mut();
                copy_plane(y, dst_y, stride_y as usize, width_y, frame.height as usize)?;
                let rows = frame.height.div_ceil(2) as usize;
                copy_plane(
                    uv,
                    dst_uv,
                    stride_uv as usize,
                    width_y.next_multiple_of(2),
                    rows,
                )?;
                if scaled {
                    buffer = buffer.scale(width, height);
                }
                self.capture(buffer);
            }
            PixelFormat::Bgra => {
                let [(pixels, stride)] = planes(frame)?;
                if stride < frame.width as usize * 4
                    || pixels.len() < stride * frame.height as usize
                {
                    return Err(too_short());
                }
                let mut buffer = I420Buffer::new(frame.width, frame.height);
                let (stride_y, stride_u, stride_v) = buffer.strides();
                let (dst_y, dst_u, dst_v) = buffer.data_mut();
                // libyuv names formats by little-endian word: its ARGB is B, G, R, A in memory.
                yuv_helper::argb_to_i420(
                    pixels,
                    stride as u32,
                    dst_y,
                    stride_y,
                    dst_u,
                    stride_u,
                    dst_v,
                    stride_v,
                    frame.width as i32,
                    frame.height as i32,
                );
                if scaled {
                    buffer = buffer.scale(width, height);
                }
                self.capture(buffer);
            }
        }
        Ok(true)
    }

    fn capture<B: VideoBuffer + 'static>(&self, buffer: B) {
        let mut frame = RtcFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us: 0,
            frame_metadata: None,
            buffer: Box::new(buffer) as Box<dyn VideoBuffer>,
        };
        let Some(screen) = &self.screen else {
            frame.timestamp_us = self.elapsed();
            self.source.capture_frame(&frame);
            return;
        };
        let mut last = screen.last.lock().unwrap_or_else(PoisonError::into_inner);
        frame.timestamp_us = self.elapsed();
        self.source.capture_frame(&frame);
        *last = Some((frame, Instant::now()));
    }

    fn elapsed(&self) -> i64 {
        // WebRTC takes 0 for "now" on another clock.
        self.started.elapsed().as_micros().max(1) as i64
    }

    /// Sends the last picture of a still screen again, for as long as the screen is shared.
    async fn keep_showing(self) {
        let Some(screen) = self.screen.clone() else {
            return;
        };
        while self.is_live() {
            tokio::time::sleep(STILL / 3).await;
            let mut last = screen.last.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((frame, sent)) = last.as_mut()
                && sent.elapsed() >= STILL
                && self.is_live()
            {
                frame.timestamp_us = self.elapsed();
                self.source.capture_frame(&*frame);
                *sent = Instant::now();
            }
        }
    }

    /// Whether frames still go anywhere.
    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    /// Stops taking frames at once. The publication itself ends with `stop_video`.
    pub fn stop(&self) {
        self.live.store(false, Ordering::Release);
    }
}

/// The size a screen of `width` by `height` goes out at: its own shape, no larger than Ring sends,
/// and even, as video wants.
pub fn screen_size(width: u32, height: u32) -> (u32, u32) {
    let (long, short) = (width.max(height).max(1), width.min(height).max(1));
    let scale = (f64::from(SCREEN_MAX_WIDTH) / f64::from(long))
        .min(f64::from(SCREEN_MAX_HEIGHT) / f64::from(short))
        .min(1.0);
    let side = |length: u32| (((f64::from(length) * scale).round() as u32) & !1).max(2);
    (side(width), side(height))
}

fn too_short() -> Error {
    Error::Media("a camera frame is shorter than its size".into())
}

/// No camera or screen has a longer side.
const MAX_SIDE: u32 = 16_384;

fn planes<'a, const N: usize>(frame: &CameraFrame<'a>) -> Result<[(&'a [u8], usize); N]> {
    if frame.width == 0 || frame.height == 0 || frame.width > MAX_SIDE || frame.height > MAX_SIDE {
        return Err(Error::Media(format!(
            "a camera frame cannot be {}x{}",
            frame.width, frame.height
        )));
    }
    frame.planes.try_into().map_err(|_| {
        Error::Media(format!(
            "this camera format has {N} planes, not {}",
            frame.planes.len()
        ))
    })
}

fn copy_plane(
    (src, src_stride): (&[u8], usize),
    dst: &mut [u8],
    dst_stride: usize,
    row: usize,
    rows: usize,
) -> Result<()> {
    if src_stride < row || rows == 0 || src.len() < src_stride * (rows - 1) + row {
        return Err(too_short());
    }
    if src_stride == dst_stride && src.len() >= dst_stride * rows {
        dst[..dst_stride * rows].copy_from_slice(&src[..dst_stride * rows]);
        return Ok(());
    }
    for (from, to) in src
        .chunks(src_stride)
        .zip(dst.chunks_mut(dst_stride))
        .take(rows)
    {
        to[..row].copy_from_slice(&from[..row]);
    }
    Ok(())
}

/// The camera or screen this device publishes.
pub(crate) struct Published {
    feed: CameraFeed,
    sid: TrackSid,
}

pub(crate) async fn publish_camera(
    room: &Room,
    width: u32,
    height: u32,
) -> Result<(CameraFeed, Published)> {
    let size = (
        width.clamp(1, MAX_WIDTH.max(MAX_HEIGHT)),
        height.clamp(1, MAX_WIDTH.max(MAX_HEIGHT)),
    );
    let options = TrackPublishOptions {
        source: TrackSource::Camera,
        video_codec: VideoCodec::VP8,
        simulcast: true,
        ..Default::default()
    };
    publish(room, size, options, None)
        .await
        .map_err(|e| Error::Media(format!("could not turn on the camera: {e}")))
}

pub(crate) async fn publish_screen(
    room: &Room,
    width: u32,
    height: u32,
) -> Result<(CameraFeed, Published)> {
    let size = screen_size(width, height);
    let copy = VideoPreset::new(1280, 720, SCREEN_COPY_BITRATE, f64::from(SCREEN_MAX_FPS));
    let options = TrackPublishOptions {
        source: TrackSource::Screenshare,
        video_codec: VideoCodec::VP8,
        video_encoding: Some(VideoEncoding {
            max_bitrate: SCREEN_BITRATE,
            max_framerate: f64::from(SCREEN_MAX_FPS),
        }),
        // A small window has no smaller copy worth sending.
        simulcast: size.0.max(size.1) > copy.width,
        simulcast_layers: Some(vec![copy]),
        ..Default::default()
    };
    let (feed, published) = publish(room, size, options, Some(Arc::default()))
        .await
        .map_err(|e| Error::Media(format!("could not share the screen: {e}")))?;
    tokio::spawn(feed.clone().keep_showing());
    Ok((feed, published))
}

async fn publish(
    room: &Room,
    (width, height): (u32, u32),
    options: TrackPublishOptions,
    screen: Option<Arc<Screen>>,
) -> RoomResult<(CameraFeed, Published)> {
    let source = NativeVideoSource::new(VideoResolution { width, height }, screen.is_some());
    let name = if screen.is_some() { "screen" } else { "camera" };
    let track = LocalVideoTrack::create_video_track(name, RtcVideoSource::Native(source.clone()));
    let publication = room
        .local_participant()
        .publish_track(LocalTrack::Video(track), options)
        .await?;
    let feed = CameraFeed {
        source,
        live: Arc::new(AtomicBool::new(true)),
        started: Instant::now(),
        screen,
    };
    let published = Published {
        feed: feed.clone(),
        sid: publication.sid(),
    };
    Ok((feed, published))
}

pub(crate) async fn unpublish(room: &Room, published: Published) {
    published.feed.stop();
    if let Err(e) = room
        .local_participant()
        .unpublish_track(&published.sid)
        .await
    {
        tracing::debug!(error = %e, "taking the video off the call failed");
    }
}

/// The remote cameras and shared screens being drawn, one reader task each.
#[derive(Default)]
pub(crate) struct Watching {
    cameras: HashMap<TrackSid, Watched>,
}

struct Watched {
    identity: String,
    publication: RemoteTrackPublication,
    /// A camera whose owner shares their screen: the screen shows instead.
    hidden: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Watched {
    fn is_screen(&self) -> bool {
        self.publication.source() == TrackSource::Screenshare
    }
}

impl Watching {
    pub fn start(
        &mut self,
        identity: String,
        track: &RemoteVideoTrack,
        publication: RemoteTrackPublication,
        sink: FrameSink,
    ) {
        let mut frames = NativeVideoStream::new(track.rtc_track());
        let hidden = Arc::new(AtomicBool::new(false));
        let (owner, behind) = (identity.clone(), Arc::clone(&hidden));
        let task = tokio::spawn(async move {
            while let Some(frame) = frames.next().await {
                if behind.load(Ordering::Relaxed) {
                    continue;
                }
                let sink = Arc::clone(&sink);
                // Conversion and the app's own work are too long for an async worker.
                let identity = identity.clone();
                let delivered = tokio::task::spawn_blocking(move || {
                    if let Some(frame) = upright(&*frame.buffer, frame.rotation) {
                        sink(&identity, frame);
                    }
                })
                .await;
                if delivered.is_err() {
                    return;
                }
            }
        });
        let watched = Watched {
            identity: owner,
            publication,
            hidden,
            task,
        };
        let sid = watched.publication.sid();
        if let Some(previous) = self.cameras.insert(sid, watched) {
            previous.task.abort();
        }
        self.choose();
        self.share_quality();
    }

    pub fn stop(&mut self, sid: &TrackSid) {
        if let Some(watched) = self.cameras.remove(sid) {
            watched.task.abort();
            self.choose();
            self.share_quality();
        }
    }

    /// Hides the camera of whoever shares their screen: one person is one picture.
    pub fn choose(&self) {
        let sharing: HashSet<&str> = self
            .cameras
            .values()
            .filter(|w| w.is_screen() && !w.publication.is_muted())
            .map(|w| w.identity.as_str())
            .collect();
        for watched in self.cameras.values() {
            let hidden = !watched.is_screen() && sharing.contains(watched.identity.as_str());
            watched.hidden.store(hidden, Ordering::Relaxed);
        }
    }

    /// One or two cameras fill the window, so they come at full size. More share it, so each
    /// comes at the layer that fits its tile and the total stays about the same. A screen is there
    /// to be read, and always comes at full size, with the cameras small beside it.
    fn share_quality(&self) {
        let quality = match self.cameras.len() {
            _ if self.cameras.values().any(Watched::is_screen) => VideoQuality::Low,
            0..=2 => VideoQuality::High,
            3..=6 => VideoQuality::Medium,
            _ => VideoQuality::Low,
        };
        for watched in self.cameras.values() {
            if watched.publication.simulcasted() {
                watched
                    .publication
                    .set_video_quality(if watched.is_screen() {
                        VideoQuality::High
                    } else {
                        quality
                    });
            }
        }
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        for watched in self.cameras.values() {
            watched.task.abort();
        }
    }
}

/// Converts to BGRA and applies the rotation a phone sends beside its frames.
fn upright(buffer: &dyn VideoBuffer, rotation: VideoRotation) -> Option<Frame> {
    let (width, height) = (buffer.width(), buffer.height());
    if width == 0 || height == 0 {
        return None;
    }
    let mut bgra = vec![0u8; width as usize * height as usize * 4];
    // libyuv names formats by little-endian word: its ARGB is B, G, R, A in memory.
    buffer.to_argb(
        VideoFormatType::ARGB,
        &mut bgra,
        width * 4,
        width as i32,
        height as i32,
    );
    Some(rotate(
        Frame {
            width,
            height,
            bgra,
        },
        rotation,
    ))
}

fn rotate(frame: Frame, rotation: VideoRotation) -> Frame {
    let (width, height) = (frame.width as usize, frame.height as usize);
    let turned = match rotation {
        VideoRotation::VideoRotation0 => return frame,
        VideoRotation::VideoRotation180 => (frame.width, frame.height),
        VideoRotation::VideoRotation90 | VideoRotation::VideoRotation270 => {
            (frame.height, frame.width)
        }
    };
    let mut out = vec![0u8; frame.bgra.len()];
    let out_width = turned.0 as usize;
    for (y, row) in frame.bgra.chunks_exact(width * 4).enumerate() {
        for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
            let (to_x, to_y) = match rotation {
                VideoRotation::VideoRotation0 => (x, y),
                VideoRotation::VideoRotation90 => (height - 1 - y, x),
                VideoRotation::VideoRotation180 => (width - 1 - x, height - 1 - y),
                VideoRotation::VideoRotation270 => (y, width - 1 - x),
            };
            let at = (to_y * out_width + to_x) * 4;
            out[at..at + 4].copy_from_slice(pixel);
        }
    }
    Frame {
        width: turned.0,
        height: turned.1,
        bgra: out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, pixels: &[u8]) -> Frame {
        Frame {
            width,
            height,
            bgra: pixels.iter().flat_map(|p| [*p, 0, 0, 255]).collect(),
        }
    }

    /// 1 2 3
    /// 4 5 6
    fn sample() -> Frame {
        frame(3, 2, &[1, 2, 3, 4, 5, 6])
    }

    #[test]
    fn rotation_is_clockwise() {
        assert_eq!(
            rotate(sample(), VideoRotation::VideoRotation90),
            frame(2, 3, &[4, 1, 5, 2, 6, 3])
        );
        assert_eq!(
            rotate(sample(), VideoRotation::VideoRotation180),
            frame(3, 2, &[6, 5, 4, 3, 2, 1])
        );
        assert_eq!(
            rotate(sample(), VideoRotation::VideoRotation270),
            frame(2, 3, &[3, 6, 2, 5, 1, 4])
        );
        assert_eq!(rotate(sample(), VideoRotation::VideoRotation0), sample());
    }

    #[test]
    fn frames_are_bgra() {
        // A flat red frame in I420 (BT.601 limited range): Y 81, U 90, V 240.
        let mut buffer = I420Buffer::new(16, 16);
        let (y, u, v) = buffer.data_mut();
        y.fill(81);
        u.fill(90);
        v.fill(240);
        let frame = upright(&buffer, VideoRotation::VideoRotation0).unwrap();
        assert_eq!((frame.width, frame.height), (16, 16));
        let [b, g, r, a] = frame.bgra[..4] else {
            unreachable!()
        };
        assert!(r > 240 && g < 15 && b < 15 && a == 255, "{b} {g} {r} {a}");
    }

    #[test]
    fn a_screen_keeps_its_shape_within_what_ring_sends() {
        assert_eq!(screen_size(1920, 1080), (1920, 1080));
        assert_eq!(screen_size(3840, 2160), (1920, 1080));
        assert_eq!(screen_size(1080, 2400), (864, 1920));
        assert_eq!(screen_size(3440, 1440), (1920, 804));
        assert_eq!(screen_size(1600, 1200), (1440, 1080));
        // A window goes out as it is, but for an odd line.
        assert_eq!(screen_size(801, 601), (800, 600));
        assert_eq!(screen_size(0, 1), (2, 2));
    }

    #[test]
    fn padded_planes_are_copied_without_the_padding() {
        let src = [1, 2, 9, 9, 3, 4, 9, 9];
        let mut dst = [0; 4];
        copy_plane((&src, 4), &mut dst, 2, 2, 2).unwrap();
        assert_eq!(dst, [1, 2, 3, 4]);
        assert!(copy_plane((&src, 4), &mut dst, 2, 2, 3).is_err());
        assert!(copy_plane((&src, 1), &mut dst, 2, 2, 2).is_err());
    }
}
