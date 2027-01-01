//! This computer's screen, or one of its windows, shared with a call.
//!
//! On most desktops the XDG ScreenCast portal asks the person what to show and hands over the
//! pictures through PipeWire (always under Flatpak). X11 desktops without that portal let Ring
//! capture a monitor by itself, and then Ring asks (`ui::share`).
//!
//! The newest picture waits for its turn, 15 times a second at most, so the last change always
//! goes out and a screen on which nothing moves costs nothing. ring-core scales the pictures.
//!
//! As for the camera, GStreamer's plugins are looked up when a screen is shared.

use std::borrow::Cow;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ashpd::desktop::ResponseError;
use ashpd::desktop::screencast::{
    CursorMode, Screencast, SelectSourcesOptions, SourceType, Streams,
};
use ashpd::desktop::{CreateSessionOptions, Session};
use futures_util::StreamExt;
use gst::prelude::*;
use gst_video::prelude::*;
use ring_core::video::{CameraFeed, CameraFrame, PixelFormat, SCREEN_MAX_FPS};

use tokio::sync::oneshot;

use crate::{camera, notify, runtime};

/// How long the first picture may take.
const FIRST_PICTURE: Duration = Duration::from_secs(10);
/// How long the portal may take to answer a question that asks nobody.
const PORTAL: Duration = Duration::from_secs(3);
/// What Ring uses of GStreamer's plugins to share a screen, named as in its registry.
pub const FEATURES: &[&str] = &["capsfilter", "videoconvert", "pipewiresrc", "ximagesrc"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShareError {
    /// The person closed the question without choosing anything.
    Cancelled,
    /// Neither the desktop nor GStreamer's installed plugins let Ring see a screen.
    Unsupported,
    /// What was chosen gives no pictures.
    Failed,
}

impl ShareError {
    /// What to tell the person, who knows already when they chose nothing.
    pub fn message(self) -> Option<&'static str> {
        match self {
            ShareError::Cancelled => None,
            ShareError::Unsupported => Some(
                "This desktop doesn\u{2019}t let Ring share the screen. It needs a screen cast portal and PipeWire.",
            ),
            ShareError::Failed => Some("Ring couldn\u{2019}t share your screen."),
        }
    }
}

/// What the person chose to share.
#[derive(Debug)]
pub enum Source {
    /// A screen or window, chosen in the desktop's own dialog.
    Portal(PortalCast),
    /// A part of the X11 screen: where a monitor is on it, in pixels.
    Monitor(Area),
    /// Debug builds: a `videotestsrc` pattern.
    Test(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The portal's side of a shared screen. Dropping it ends it there too, so the desktop takes its
/// sign that the screen is being shared away.
#[derive(Debug)]
pub struct PortalCast {
    session: Arc<Session<Screencast>>,
    node: u32,
    remote: OwnedFd,
    /// Dropped with this, which tells whoever listens for its end to stop.
    listening: Option<oneshot::Sender<()>>,
}

impl Drop for PortalCast {
    fn drop(&mut self) {
        let session = self.session.clone();
        runtime::spawn(async move {
            // Over already when the person ended it there.
            let _ = session.close().await;
        });
    }
}

/// A screen that is being shared. Dropping it ends that.
pub struct Screen {
    pipeline: gst::Pipeline,
    feed: Arc<Feed>,
    cast: Option<PortalCast>,
    size: (u32, u32),
    serial: u64,
}

/// Where the pictures go.
#[derive(Default)]
struct Feed {
    /// The call, once it has the screen.
    call: Mutex<Option<CameraFeed>>,
    /// The call has not seen the newest picture yet: it only just took the screen.
    fresh: AtomicBool,
    over: AtomicBool,
}

impl Feed {
    fn get(&self) -> Option<CameraFeed> {
        self.call
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn replace(&self, feed: Option<CameraFeed>) -> Option<CameraFeed> {
        let fresh = feed.is_some();
        let before = std::mem::replace(
            &mut *self.call.lock().unwrap_or_else(PoisonError::into_inner),
            feed,
        );
        self.fresh.store(fresh, Ordering::Release);
        before
    }
}

impl Screen {
    /// Tells it from any other screen or camera that was on.
    pub fn serial(&self) -> u64 {
        self.serial
    }

    /// The size it had at first. Windows change theirs.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Sends the pictures to the call from now on.
    pub fn send_to(&self, feed: CameraFeed) {
        self.feed.replace(Some(feed));
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.feed.over.store(true, Ordering::Release);
        if let Some(feed) = self.feed.replace(None) {
            feed.stop();
        }
        let pipeline = self.pipeline.clone();
        let cast = self.cast.take();
        runtime::spawn_blocking(move || {
            let _ = pipeline.set_state(gst::State::Null);
            if let Some(bus) = pipeline.bus() {
                bus.unset_sync_handler();
            }
            drop(cast);
        });
    }
}

/// Debug builds only: `RING_TEST_SCREEN` stands in for the choice. `none` and `cancel` fail that
/// way, `x11` skips the portal, and anything else is a `videotestsrc` pattern (`smpte`, `ball`, …).
fn test_screen() -> Option<String> {
    if cfg!(debug_assertions) {
        std::env::var("RING_TEST_SCREEN")
            .ok()
            .filter(|v| !v.is_empty())
    } else {
        None
    }
}

/// Asks the person through the desktop what to share, and waits for as long as they take.
/// `None` when this desktop cannot ask.
pub async fn ask_desktop() -> Result<Option<Source>, ShareError> {
    match test_screen().as_deref() {
        Some("none") => return Err(ShareError::Unsupported),
        Some("cancel") => return Err(ShareError::Cancelled),
        Some("x11") => return Ok(None),
        Some(pattern) => return Ok(Some(Source::Test(pattern.to_string()))),
        None => {}
    }
    if !plugin("pipewiresrc").await {
        tracing::info!("no PipeWire plugin for GStreamer, so no screen from the portal");
        return Ok(None);
    }
    // The portal has to know who asks before it is asked for anything.
    notify::register_with_portal().await;
    let found = tokio::time::timeout(PORTAL, async {
        let portal = Screencast::new().await?;
        let kinds = portal.available_source_types().await?;
        // The pointer is part of what people show; an old portal has no say in it.
        let pointer = portal.available_cursor_modes().await.unwrap_or_default();
        Ok::<_, ashpd::Error>((portal, kinds, pointer))
    })
    .await;
    let (portal, kinds, pointer) = match found {
        Ok(Ok(found)) => found,
        Ok(Err(err)) => {
            tracing::info!("no screen cast portal: {err}");
            return Ok(None);
        }
        Err(_) => {
            tracing::warn!("the screen cast portal did not answer");
            return Ok(None);
        }
    };
    let kinds = kinds & (SourceType::Monitor | SourceType::Window);
    if kinds.is_empty() {
        return Ok(None);
    }
    let asked = async {
        let session = Arc::new(
            portal
                .create_session(CreateSessionOptions::default())
                .await?,
        );
        let mut options = SelectSourcesOptions::default()
            .set_sources(kinds)
            .set_multiple(false);
        if pointer.contains(CursorMode::Embedded) {
            options = options.set_cursor_mode(CursorMode::Embedded);
        }
        portal.select_sources(&session, options).await?.response()?;
        let chosen: Streams = portal
            .start(&session, None, Default::default())
            .await?
            .response()?;
        let Some(node) = chosen.streams().first().map(|s| s.pipe_wire_node_id()) else {
            return Ok(None);
        };
        let remote = portal
            .open_pipe_wire_remote(&session, Default::default())
            .await?;
        Ok(Some(PortalCast {
            session,
            node,
            remote,
            listening: None,
        }))
    };
    match asked.await {
        Ok(Some(cast)) => Ok(Some(Source::Portal(cast))),
        Ok(None) => Err(ShareError::Failed),
        Err(ashpd::Error::Response(ResponseError::Cancelled)) => Err(ShareError::Cancelled),
        Err(err) => {
            tracing::warn!("asking for the screen failed: {err}");
            Err(ShareError::Failed)
        }
    }
}

/// Whether Ring may capture the X11 screen itself: outside a sandbox, with the plugin for it.
pub async fn captures_x11() -> bool {
    !ashpd::is_sandboxed() && plugin("ximagesrc").await
}

async fn plugin(name: &'static str) -> bool {
    tokio::task::spawn_blocking(move || {
        camera::initialized() && gst::ElementFactory::find(name).is_some()
    })
    .await
    .unwrap_or(false)
}

/// Starts capturing `source` and waits for its first picture. The receiver hears when it ends by
/// itself: the person ended it from the desktop, or closed the window.
pub async fn open(mut source: Source) -> Result<(Screen, async_channel::Receiver<()>), ShareError> {
    let (ended, endings) = async_channel::bounded(1);
    if let Source::Portal(cast) = &mut source {
        let session = cast.session.clone();
        let ended = ended.clone();
        let (listening, over) = oneshot::channel();
        cast.listening = Some(listening);
        runtime::spawn(async move {
            let Ok(mut closed) = session.receive_closed().await else {
                return;
            };
            tokio::select! {
                _ = closed.next() => { let _ = ended.try_send(()); }
                // Ring itself ended it.
                _ = over => {}
            }
        });
    }
    let (first, picture) = async_channel::bounded(1);
    let started = tokio::task::spawn_blocking(move || {
        if !camera::initialized() {
            return Err(ShareError::Unsupported);
        }
        start(source, first, ended)
    });
    let mut screen = started.await.map_err(|err| {
        tracing::warn!("starting to capture the screen failed: {err}");
        ShareError::Failed
    })??;
    let size = tokio::select! {
        size = tokio::time::timeout(FIRST_PICTURE, picture.recv()) => size.ok().and_then(Result::ok),
        _ = endings.recv() => None,
    };
    let Some(size) = size else {
        tracing::warn!("the screen gave no picture");
        return Err(ShareError::Failed);
    };
    tracing::info!("sharing a screen of {}x{}", size.0, size.1);
    screen.size = size;
    Ok((screen, endings))
}

fn missing(name: &str, err: &dyn std::fmt::Display) -> ShareError {
    tracing::warn!("GStreamer cannot make \u{201c}{name}\u{201d}: {err}");
    ShareError::Unsupported
}

fn element(name: &str) -> Result<gst::Element, ShareError> {
    gst::ElementFactory::make(name)
        .build()
        .map_err(|err| missing(name, &err))
}

fn caps(text: &str) -> Result<gst::Element, ShareError> {
    let filter = element("capsfilter")?;
    filter.set_property("caps", text.parse::<gst::Caps>().expect("valid caps"));
    Ok(filter)
}

/// source ! [caps !] videoconvert ! the newest picture. Converting is only for what gives its
/// pictures in another order than blue, green, red.
fn start(
    source: Source,
    first: async_channel::Sender<(u32, u32)>,
    ended: async_channel::Sender<()>,
) -> Result<Screen, ShareError> {
    let (capture, format, cast) = match source {
        Source::Portal(cast) => {
            let capture = element("pipewiresrc")?;
            capture.set_property("fd", cast.remote.as_raw_fd());
            capture.set_property("path", cast.node.to_string());
            capture.set_property("do-timestamp", true);
            (capture, None, Some(cast))
        }
        Source::Monitor(area) => {
            let capture = element("ximagesrc")?;
            capture.set_property("use-damage", false);
            capture.set_property("show-pointer", true);
            capture.set_property("startx", area.x);
            capture.set_property("starty", area.y);
            capture.set_property("endx", area.x + area.width.max(1) - 1);
            capture.set_property("endy", area.y + area.height.max(1) - 1);
            let rate = format!("video/x-raw,framerate={SCREEN_MAX_FPS}/1");
            (capture, Some(caps(&rate)?), None)
        }
        Source::Test(pattern) => {
            let capture = element("videotestsrc")?;
            capture.set_property("is-live", true);
            capture.set_property_from_str("pattern", &pattern);
            let size = "video/x-raw,format=BGRx,width=2560,height=1440,framerate=60/1";
            (capture, Some(caps(size)?), None)
        }
    };
    let convert = element("videoconvert")?;
    let newest = gst_app::AppSink::builder()
        .caps(
            &gst::Caps::builder("video/x-raw")
                .field("format", gst::List::new(["BGRx", "BGRA"]))
                .build(),
        )
        .sync(false)
        .max_buffers(1)
        .drop(true)
        .build();

    // A window comes as a corner of a larger picture on some desktops. Converting can lose where
    // it is, so that is read on the way in.
    let shown: Arc<Mutex<Option<Area>>> = Arc::default();
    if let Some(pad) = capture.static_pad("src") {
        let shown = shown.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let area = info.buffer().and_then(|buffer| {
                let (x, y, width, height) = buffer.meta::<gst_video::VideoCropMeta>()?.rect();
                Some(Area {
                    x,
                    y,
                    width,
                    height,
                })
            });
            *shown.lock().unwrap_or_else(PoisonError::into_inner) = area;
            gst::PadProbeReturn::Ok
        });
    }

    let pipeline = gst::Pipeline::new();
    let feed = Arc::<Feed>::default();
    // From here on dropping it ends the capture again.
    let screen = Screen {
        pipeline: pipeline.clone(),
        feed: feed.clone(),
        cast,
        size: (0, 0),
        serial: camera::next_serial(),
    };
    let chain: Vec<gst::Element> = [
        Some(capture),
        format,
        Some(convert),
        Some(newest.clone().upcast()),
    ]
    .into_iter()
    .flatten()
    .collect();
    let built = |err: gst::glib::BoolError| {
        tracing::warn!("building the screen pipeline failed: {err}");
        ShareError::Failed
    };
    pipeline.add_many(&chain).map_err(built)?;
    gst::Element::link_many(&chain).map_err(built)?;

    if let Some(bus) = pipeline.bus() {
        bus.set_sync_handler(move |_, message| {
            match message.view() {
                gst::MessageView::Error(error) => {
                    tracing::info!("the shared screen ended: {}", error.error());
                    let _ = ended.try_send(());
                }
                gst::MessageView::Eos(_) => {
                    let _ = ended.try_send(());
                }
                _ => {}
            }
            gst::BusSyncReply::Drop
        });
    }
    // A refusal is on the bus as well; the first picture is what counts.
    let _ = pipeline.set_state(gst::State::Playing);
    runtime::spawn_blocking(move || pump(&newest, &shown, &feed, &first));
    Ok(screen)
}

/// Hands the newest picture to the call each time its turn comes, until the sharing is over.
fn pump(
    newest: &gst_app::AppSink,
    shown: &Mutex<Option<Area>>,
    feed: &Feed,
    first: &async_channel::Sender<(u32, u32)>,
) {
    let turn = Duration::from_secs(1) / SCREEN_MAX_FPS;
    let mut last: Option<gst::Sample> = None;
    while !feed.over.load(Ordering::Acquire) {
        let began = Instant::now();
        let sample = newest.try_pull_sample(gst::ClockTime::from_mseconds(100));
        let changed = sample.is_some();
        if changed {
            last = sample;
        }
        // A call that only just took the screen needs a picture, also when nothing moves.
        if let Some(sample) = last.as_ref()
            && (changed || feed.fresh.load(Ordering::Acquire))
        {
            let area = *shown.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(size) = show(sample, area, feed) {
                // Only the first is waited for.
                let _ = first.try_send(size);
            }
        }
        if let Some(rest) = turn.checked_sub(began.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

/// Sends one picture to the call, if the call takes them yet. Returns the picture's size.
fn show(sample: &gst::Sample, area: Option<Area>, feed: &Feed) -> Option<(u32, u32)> {
    let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(sample.buffer()?, &info).ok()?;
    let area = within(area, frame.width(), frame.height())?;
    let size = (area.width, area.height);
    let Some(call) = feed.get() else {
        return Some(size);
    };
    feed.fresh.store(false, Ordering::Release);
    let stride = usize::try_from(*frame.plane_stride().first()?).ok()?;
    let (pixels, stride) = cut(frame.plane_data(0).ok()?, stride, area)?;
    let picture = CameraFrame {
        format: PixelFormat::Bgra,
        width: area.width,
        height: area.height,
        planes: &[(&pixels, stride)],
    };
    if let Err(err) = call.push(&picture) {
        tracing::debug!("a picture of the screen was not sent: {err}");
    }
    Some(size)
}

/// The part of a `width` by `height` picture that is the shared window, or all of it.
fn within(area: Option<Area>, width: u32, height: u32) -> Option<Area> {
    let whole = Area {
        x: 0,
        y: 0,
        width,
        height,
    };
    if width == 0 || height == 0 {
        return None;
    }
    let Some(area) = area.filter(|a| a.x < width && a.y < height) else {
        return Some(whole);
    };
    let (width, height) = (
        area.width.min(width - area.x),
        area.height.min(height - area.y),
    );
    // Without a size the desktop means all of it.
    Some(if width == 0 || height == 0 {
        whole
    } else {
        Area {
            width,
            height,
            ..area
        }
    })
}

/// The pixels of `area`, and their stride. They are copied only when the last row would end
/// before its stride does.
fn cut(pixels: &[u8], stride: usize, area: Area) -> Option<(Cow<'_, [u8]>, usize)> {
    let row = area.width as usize * 4;
    let rows = area.height as usize;
    let pixels = pixels.get(area.y as usize * stride + area.x as usize * 4..)?;
    if stride < row || pixels.len() < stride * (rows - 1) + row {
        return None;
    }
    if pixels.len() >= stride * rows {
        return Some((Cow::Borrowed(pixels), stride));
    }
    let mut copy = Vec::with_capacity(row * rows);
    for line in pixels.chunks(stride).take(rows) {
        copy.extend_from_slice(&line[..row]);
    }
    Some((Cow::Owned(copy), row))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: u32, y: u32, width: u32, height: u32) -> Area {
        Area {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_window_is_cut_out_of_the_picture_it_comes_in() {
        let whole = Some(area(0, 0, 100, 50));
        assert_eq!(within(None, 100, 50), whole);
        assert_eq!(within(Some(area(0, 0, 0, 0)), 100, 50), whole);
        assert_eq!(within(Some(area(100, 0, 5, 5)), 100, 50), whole);
        let window = area(10, 5, 30, 20);
        assert_eq!(within(Some(window), 100, 50), Some(window));
        // One that reaches past the picture ends with it.
        let past = Some(area(90, 40, 30, 20));
        assert_eq!(within(past, 100, 50), Some(area(90, 40, 10, 10)));
        assert_eq!(within(None, 0, 50), None);
    }

    #[test]
    fn its_rows_are_whole() {
        // Four pixels in three rows; the number of each pixel in all its bytes.
        let pixels: Vec<u8> = (0..12).flat_map(|p| [p; 4]).collect();
        let numbers = |area| {
            let (cut, stride) = cut(&pixels, 16, area).expect("in the picture");
            assert!(cut.len() >= stride * area.height as usize);
            let rows = cut.chunks(stride).take(area.height as usize);
            rows.flat_map(|row| row.iter().step_by(4).take(area.width as usize))
                .copied()
                .collect::<Vec<u8>>()
        };
        assert_eq!(numbers(area(0, 0, 4, 3)), (0..12).collect::<Vec<u8>>());
        assert_eq!(numbers(area(0, 0, 2, 2)), [0, 1, 4, 5]);
        assert_eq!(numbers(area(2, 1, 2, 2)), [6, 7, 10, 11]);
        assert!(cut(&pixels, 16, area(0, 2, 4, 2)).is_none());
    }
}
