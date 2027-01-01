//! Call video (feature `media`): one camera track published, every remote camera delivered as
//! ready-to-draw frames.
//!
//! The app owns the camera and the drawing, because both belong to the platform (GStreamer and
//! GTK on Linux, MediaCapture and WinUI on Windows). This module owns everything between: the
//! LiveKit publication, colour conversion, rotation, and how much each remote camera costs.
//!
//! - Receiving: pass a [`FrameSink`] in [`crate::media::MediaOptions::frames`]. It gets upright
//!   BGRA frames, and [`crate::media::MediaEvent::Camera`] says whose camera is on, or who shares
//!   their screen. Somebody who does both is seen by their screen.
//! - Sending: [`crate::media::CallMedia::start_camera`] publishes a camera and returns the
//!   [`CameraFeed`] the app pushes frames into.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use futures_util::StreamExt;
use livekit::options::{TrackPublishOptions, VideoCodec};
use livekit::prelude::*;
use livekit::track::VideoQuality;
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
}

/// A camera frame owned by the caller.
#[derive(Clone, Copy, Debug)]
pub struct CameraFrame<'a> {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    /// The planes, top row first, each with its stride in bytes: Y, U, V for I420; Y, UV for
    /// NV12.
    pub planes: &'a [(&'a [u8], usize)],
}

/// The published camera. Clones push into the same camera; [`CameraFeed::stop`] or
/// [`crate::media::CallMedia::stop_camera`] turns it off.
#[derive(Clone)]
pub struct CameraFeed {
    source: NativeVideoSource,
    live: Arc<AtomicBool>,
    started: Instant,
}

impl CameraFeed {
    /// Sends one frame. Returns whether the camera is still on; stop capturing when it is not.
    pub fn push(&self, frame: &CameraFrame<'_>) -> Result<bool> {
        if !self.live.load(Ordering::Acquire) {
            return Ok(false);
        }
        let timestamp_us = self.started.elapsed().as_micros() as i64;
        match frame.format {
            PixelFormat::I420 => {
                let [y, u, v] = planes(frame)?;
                let mut buffer = I420Buffer::new(frame.width, frame.height);
                let (stride_y, stride_u, stride_v) = buffer.strides();
                let (width, half) = (frame.width as usize, frame.width.div_ceil(2) as usize);
                let (dst_y, dst_u, dst_v) = buffer.data_mut();
                copy_plane(y, dst_y, stride_y as usize, width, frame.height as usize)?;
                let rows = frame.height.div_ceil(2) as usize;
                copy_plane(u, dst_u, stride_u as usize, half, rows)?;
                copy_plane(v, dst_v, stride_v as usize, half, rows)?;
                self.capture(buffer, timestamp_us);
            }
            PixelFormat::Nv12 => {
                let [y, uv] = planes(frame)?;
                let mut buffer = NV12Buffer::new(frame.width, frame.height);
                let (stride_y, stride_uv) = buffer.strides();
                let width = frame.width as usize;
                let (dst_y, dst_uv) = buffer.data_mut();
                copy_plane(y, dst_y, stride_y as usize, width, frame.height as usize)?;
                let rows = frame.height.div_ceil(2) as usize;
                copy_plane(
                    uv,
                    dst_uv,
                    stride_uv as usize,
                    width.next_multiple_of(2),
                    rows,
                )?;
                self.capture(buffer, timestamp_us);
            }
        }
        Ok(true)
    }

    fn capture<B: VideoBuffer + 'static>(&self, buffer: B, timestamp_us: i64) {
        let buffer: Box<dyn VideoBuffer> = Box::new(buffer);
        self.source.capture_frame(&RtcFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us,
            frame_metadata: None,
            buffer,
        });
    }

    /// Whether frames still go anywhere.
    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    /// Stops taking frames at once. The publication itself ends with `stop_camera`.
    pub fn stop(&self) {
        self.live.store(false, Ordering::Release);
    }
}

fn planes<'a, const N: usize>(frame: &CameraFrame<'a>) -> Result<[(&'a [u8], usize); N]> {
    if frame.width == 0 || frame.height == 0 || frame.width > 4096 || frame.height > 4096 {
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
        return Err(Error::Media(
            "a camera frame is shorter than its size".into(),
        ));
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

/// The camera this device publishes.
pub(crate) struct Published {
    feed: CameraFeed,
    sid: TrackSid,
}

pub(crate) async fn publish(
    room: &Room,
    width: u32,
    height: u32,
) -> Result<(CameraFeed, Published)> {
    let resolution = VideoResolution {
        width: width.clamp(1, MAX_WIDTH.max(MAX_HEIGHT)),
        height: height.clamp(1, MAX_WIDTH.max(MAX_HEIGHT)),
    };
    let source = NativeVideoSource::new(resolution, false);
    let track =
        LocalVideoTrack::create_video_track("camera", RtcVideoSource::Native(source.clone()));
    let publication = room
        .local_participant()
        .publish_track(
            LocalTrack::Video(track),
            TrackPublishOptions {
                source: TrackSource::Camera,
                video_codec: VideoCodec::VP8,
                simulcast: true,
                ..Default::default()
            },
        )
        .await
        .map_err(|e| Error::Media(format!("could not turn on the camera: {e}")))?;
    let feed = CameraFeed {
        source,
        live: Arc::new(AtomicBool::new(true)),
        started: Instant::now(),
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
        tracing::debug!(error = %e, "taking the camera off the call failed");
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
    /// to be read, and always comes at full size.
    fn share_quality(&self) {
        let quality = match self.cameras.len() {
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
    fn padded_planes_are_copied_without_the_padding() {
        let src = [1, 2, 9, 9, 3, 4, 9, 9];
        let mut dst = [0; 4];
        copy_plane((&src, 4), &mut dst, 2, 2, 2).unwrap();
        assert_eq!(dst, [1, 2, 3, 4]);
        assert!(copy_plane((&src, 4), &mut dst, 2, 2, 3).is_err());
        assert!(copy_plane((&src, 1), &mut dst, 2, 2, 2).is_err());
    }
}
