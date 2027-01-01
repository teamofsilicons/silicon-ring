//! This computer's camera, captured with GStreamer.
//!
//! The camera comes through the XDG Camera portal and PipeWire when it can (always under Flatpak),
//! else straight from the devices GStreamer finds, which is Video4Linux on most desktops. One
//! branch of the pipeline goes to the call at 1280x720 and 30 frames a second at most, the other
//! makes small mirrored pictures for the self view.
//!
//! Ring links GStreamer's core libraries only. Its plugins, PipeWire's and the camera itself are
//! looked up when a camera is turned on, so a computer without them just has no camera.

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use ashpd::desktop::ResponseError;
use ashpd::desktop::camera::Camera as Portal;
use gst::prelude::*;
use gst_video::prelude::*;
use ring_core::video::{
    CameraFeed, CameraFrame, Frame, MAX_FPS, MAX_HEIGHT, MAX_WIDTH, PixelFormat,
};

use crate::frames::{Frames, SELF};
use crate::{notify, runtime};

/// The longer side of a self-view picture: twice what it shows at, for high-density screens.
const SELF_VIEW: i32 = 480;
/// How long a camera may take to give its first picture.
const FIRST_PICTURE: Duration = Duration::from_secs(10);
/// How long the portal may take to answer a question that asks nobody.
const PORTAL: Duration = Duration::from_secs(3);
/// What Ring uses of GStreamer's plugins to capture a camera, named as in its registry.
pub const FEATURES: &[&str] = &[
    "queue",
    "tee",
    "capsfilter",
    "decodebin",
    "videorate",
    "videoscale",
    "videoconvert",
    "jpegdec",
    "v4l2src",
    "v4l2deviceprovider",
    "pipewiresrc",
    "pipewiredeviceprovider",
];
/// Below this many frames a second movement looks broken, so such formats come last.
const SMOOTH: f64 = 24.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CameraError {
    /// No camera, or none that GStreamer's installed plugins can use.
    NotFound,
    /// The person or the system said no.
    NotAllowed,
    /// There is a camera, but it gives no pictures.
    Failed,
}

impl CameraError {
    pub fn message(self) -> &'static str {
        match self {
            CameraError::NotFound => "Ring can\u{2019}t find a camera",
            CameraError::NotAllowed => {
                "Ring isn\u{2019}t allowed to use the camera. Allow it in your system\u{2019}s settings, then turn it on again."
            }
            CameraError::Failed => {
                "Ring couldn\u{2019}t start the camera. Another app may be using it."
            }
        }
    }
}

/// What a running camera reports.
#[derive(Debug)]
pub enum Signal {
    /// The first picture, with its size.
    Started(u32, u32),
    /// The camera stopped by itself (unplugged, or taken by the system).
    Stopped(CameraError),
}

/// A camera that is on. Dropping it turns the camera off.
pub struct Camera {
    pipeline: gst::Pipeline,
    /// Where the pictures go, once the call has published the camera.
    feed: Arc<Mutex<Option<CameraFeed>>>,
    portal: Option<PortalCameras>,
    size: (u32, u32),
    name: String,
    names: Vec<String>,
    serial: u64,
}

impl Camera {
    /// Tells one camera that was on from the next.
    pub fn serial(&self) -> u64 {
        self.serial
    }

    /// The size of the pictures it gives.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Every camera there was to choose from when this one was turned on.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Sends the pictures to the call from now on.
    pub fn send_to(&self, feed: CameraFeed) {
        self.feed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(feed);
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        if let Some(feed) = self
            .feed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            feed.stop();
        }
        let pipeline = self.pipeline.clone();
        let portal = self.portal.take();
        // Closing the device can take a moment, and the main loop drops cameras.
        runtime::spawn_blocking(move || {
            let _ = pipeline.set_state(gst::State::Null);
            if let Some(bus) = pipeline.bus() {
                bus.unset_sync_handler();
            }
            drop(portal);
        });
    }
}

/// Turns on the camera called `choice`, or the best one, and waits for its first picture.
/// Self-view pictures go to `frames`; what happens to the camera later comes on the receiver.
pub async fn open(
    choice: Option<String>,
    frames: Arc<Frames>,
) -> Result<(Camera, async_channel::Receiver<Signal>), CameraError> {
    let remote = portal_remote().await?;
    let opened = tokio::task::spawn_blocking(move || {
        if !initialized() {
            return Err(CameraError::NotFound);
        }
        let source = match remote {
            Some(remote) => match portal_source(remote, choice.as_deref()) {
                // Outside a sandbox the portal can know fewer cameras than the system does.
                Err(CameraError::NotFound) if !ashpd::is_sandboxed() => {
                    local_source(choice.as_deref())
                }
                source => source,
            },
            None => local_source(choice.as_deref()),
        }?;
        start(source, frames)
    });
    let (mut camera, signals) = opened.await.map_err(|err| {
        tracing::warn!("starting the camera failed: {err}");
        CameraError::Failed
    })??;
    match tokio::time::timeout(FIRST_PICTURE, signals.recv()).await {
        Ok(Ok(Signal::Started(width, height))) => {
            camera.size = (width, height);
            tracing::info!(
                "camera \u{201c}{}\u{201d} on at {width}x{height}",
                camera.name
            );
            Ok((camera, signals))
        }
        Ok(Ok(Signal::Stopped(err))) => Err(err),
        Ok(Err(_)) => Err(CameraError::Failed),
        Err(_) => {
            tracing::warn!("the camera \u{201c}{}\u{201d} gave no picture", camera.name);
            Err(CameraError::Failed)
        }
    }
}

pub fn initialized() -> bool {
    static INIT: OnceLock<bool> = OnceLock::new();
    *INIT.get_or_init(|| match gst::init() {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!("GStreamer did not start: {err}");
            false
        }
    })
}

/// A number of its own for every camera and screen that comes on.
pub fn next_serial() -> u64 {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    SERIAL.fetch_add(1, Ordering::Relaxed)
}

/// Debug builds only: `RING_TEST_CAMERA` stands in for the camera. `none` and `denied` fail that
/// way, `jpeg` is a camera that only gives JPEG pictures, and anything else is a `videotestsrc`
/// pattern (`smpte`, `ball`, …).
fn test_camera() -> Option<String> {
    if cfg!(debug_assertions) {
        std::env::var("RING_TEST_CAMERA")
            .ok()
            .filter(|v| !v.is_empty())
    } else {
        None
    }
}

/// The Camera portal's PipeWire connection, asking the person first when the system wants that.
/// `None` when this computer has no such portal and Ring may open devices itself.
async fn portal_remote() -> Result<Option<OwnedFd>, CameraError> {
    match test_camera().as_deref() {
        Some("none") => return Err(CameraError::NotFound),
        Some("denied") => return Err(CameraError::NotAllowed),
        Some(_) => return Ok(None),
        None => {}
    }
    let sandboxed = ashpd::is_sandboxed();
    // Outside a sandbox the portal's cameras are only of use with PipeWire's plugin.
    if !sandboxed {
        let usable = tokio::task::spawn_blocking(|| {
            initialized() && gst::ElementFactory::find("pipewiresrc").is_some()
        });
        if !usable.await.unwrap_or(false) {
            return Ok(None);
        }
    }
    // The portal has to know who asks before it is asked for anything.
    notify::register_with_portal().await;
    let found = tokio::time::timeout(PORTAL, async {
        let portal = Portal::new().await?;
        let present = portal.is_present().await?;
        Ok::<_, ashpd::Error>((portal, present))
    })
    .await;
    let portal = match found {
        Ok(Ok((portal, true))) => portal,
        Ok(Ok((_, false))) if sandboxed => return Err(CameraError::NotFound),
        Ok(Ok((_, false))) => return Ok(None),
        Ok(Err(err)) => {
            tracing::debug!("camera portal unavailable: {err}");
            return if sandboxed {
                Err(CameraError::NotFound)
            } else {
                Ok(None)
            };
        }
        Err(_) => {
            tracing::debug!("the camera portal did not answer");
            return if sandboxed {
                Err(CameraError::NotFound)
            } else {
                Ok(None)
            };
        }
    };
    // This one may wait for the person, for as long as they take.
    let access = portal
        .request_access(Default::default())
        .await
        .and_then(|request| request.response());
    match access {
        Ok(()) => {}
        // The desktop could not ask, which is not a no; Ring may open the devices itself.
        Err(ashpd::Error::Response(ResponseError::Other)) if !sandboxed => return Ok(None),
        Err(ashpd::Error::Response(_)) => return Err(CameraError::NotAllowed),
        Err(err) => {
            tracing::warn!("asking for the camera failed: {err}");
            return if sandboxed {
                Err(CameraError::NotAllowed)
            } else {
                Ok(None)
            };
        }
    }
    match portal.open_pipe_wire_remote(Default::default()).await {
        Ok(remote) => Ok(Some(remote)),
        Err(err) => {
            tracing::warn!("the camera portal gave no connection: {err}");
            if sandboxed {
                Err(CameraError::Failed)
            } else {
                Ok(None)
            }
        }
    }
}

/// The portal's PipeWire connection. The camera's source shares it with the provider that listed
/// the cameras, and names it by its number, so both stay until the camera is off.
struct PortalCameras {
    provider: Option<gst::DeviceProvider>,
    _remote: OwnedFd,
}

impl Drop for PortalCameras {
    fn drop(&mut self) {
        if let Some(provider) = self.provider.take() {
            provider.stop();
        }
    }
}

/// Where the pictures come from, and in which format to ask for them.
struct Source {
    element: gst::Element,
    format: Option<Format>,
    portal: Option<PortalCameras>,
    name: String,
    names: Vec<String>,
}

/// The cameras behind the portal's PipeWire connection.
fn portal_source(remote: OwnedFd, choice: Option<&str>) -> Result<Source, CameraError> {
    let provider = gst::DeviceProviderFactory::by_name("pipewiredeviceprovider")
        .filter(|provider| provider.find_property("fd").is_some());
    if let Some(provider) = provider {
        provider.set_property("fd", remote.as_raw_fd());
        if provider.start().is_ok() {
            let devices: Vec<gst::Device> = provider
                .devices()
                .into_iter()
                .filter(|device| device.has_classes("Video/Source"))
                .collect();
            let portal = PortalCameras {
                provider: Some(provider),
                _remote: remote,
            };
            return choose(devices, choice).map(|source| Source {
                portal: Some(portal),
                ..source
            });
        }
    }
    // An older PipeWire plugin cannot list them; its source opens the default camera.
    let element = gst::ElementFactory::make("pipewiresrc")
        .property("fd", remote.as_raw_fd())
        .build()
        .map_err(|err| missing("pipewiresrc", &err))?;
    Ok(Source {
        element,
        format: None,
        portal: Some(PortalCameras {
            provider: None,
            _remote: remote,
        }),
        name: "Camera".into(),
        names: Vec::new(),
    })
}

/// The cameras GStreamer's own device providers find (Video4Linux, or PipeWire).
fn local_source(choice: Option<&str>) -> Result<Source, CameraError> {
    if let Some(pattern) = test_camera() {
        return test_source(&pattern);
    }
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(Some("Video/Source"), None);
    if let Err(err) = monitor.start() {
        tracing::info!("looking for cameras failed: {err}");
        return Err(CameraError::NotFound);
    }
    let source = choose(monitor.devices().into_iter().collect(), choice);
    monitor.stop();
    source
}

fn test_source(pattern: &str) -> Result<Source, CameraError> {
    let size = "width=1920,height=1080,framerate=60/1";
    let (element, format) = if pattern == "jpeg" {
        // In JPEG's full range, as cameras give it.
        let bin = gst::parse::bin_from_description(
            &format!(
                "videotestsrc is-live=true ! video/x-raw,format=BGRx,{size} ! videoconvert \
                 ! video/x-raw,format=I420,colorimetry=1:4:0:0 ! jpegenc"
            ),
            true,
        )
        .map_err(|err| missing("jpegenc", &err))?;
        (bin.upcast(), None)
    } else {
        let test = element("videotestsrc")?;
        test.set_property("is-live", true);
        test.set_property_from_str("pattern", pattern);
        let caps = format!("video/x-raw,format=YUY2,{size}");
        (test, best_format(&caps.parse().expect("valid caps")))
    };
    Ok(Source {
        element,
        format,
        portal: None,
        name: "Test camera".into(),
        names: vec!["Test camera".into()],
    })
}

/// The camera called `choice`, else the first with a format Ring can use, else the first.
fn choose(devices: Vec<gst::Device>, choice: Option<&str>) -> Result<Source, CameraError> {
    let mut cameras: Vec<(gst::Device, Option<Format>)> = devices
        .into_iter()
        .map(|device| {
            let format = device.caps().and_then(|caps| best_format(&caps));
            (device, format)
        })
        .collect();
    // Infrared cameras for signing in have no colour format, so they come last.
    cameras.sort_by_key(|(_, format)| format.is_none());
    let mut names: Vec<String> = Vec::new();
    for (device, _) in &cameras {
        let name = device.display_name().to_string();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let index = choice
        .and_then(|choice| {
            cameras
                .iter()
                .position(|(device, _)| device.display_name() == choice)
        })
        .unwrap_or(0);
    if cameras.is_empty() {
        tracing::info!("no camera found");
        return Err(CameraError::NotFound);
    }
    let (device, format) = cameras.swap_remove(index);
    let name = device.display_name().to_string();
    let element = device.create_element(None).map_err(|err| {
        tracing::warn!("opening the camera \u{201c}{name}\u{201d} failed: {err}");
        CameraError::Failed
    })?;
    Ok(Source {
        element,
        format,
        portal: None,
        name,
        names,
    })
}

/// One picture format a camera offers, as caps to hold it to.
#[derive(Clone, Debug, PartialEq)]
struct Format {
    caps: gst::Caps,
    /// JPEG pictures, which need decoding.
    encoded: bool,
}

/// The format to ask a camera for: smooth first, then the largest that is no larger than Ring
/// sends, then raw over JPEG, then the rate closest to Ring's. Many cameras give 1280x720
/// smoothly only as JPEG, and left alone GStreamer takes the first raw format.
fn best_format(offered: &gst::Caps) -> Option<Format> {
    if offered.is_any() {
        return None;
    }
    let mut offered = offered.clone();
    // One structure for each combination, instead of lists of sizes and rates.
    offered.normalize();
    let (max_width, max_height) = (MAX_WIDTH as i32, MAX_HEIGHT as i32);
    offered
        .iter_with_features()
        .filter_map(|(structure, features)| {
            if !features.is_equal(&gst::CAPS_FEATURES_MEMORY_SYSTEM_MEMORY) {
                return None;
            }
            let encoded = match structure.name().as_str() {
                "video/x-raw" => false,
                "image/jpeg" => true,
                _ => return None,
            };
            if structure
                .get::<&str>("format")
                .is_ok_and(|format| format.starts_with("GRAY"))
            {
                return None;
            }
            let width = side(structure, "width", max_width)?;
            let height = side(structure, "height", max_height)?;
            let rate = rate(structure);
            let mut structure = structure.to_owned();
            structure.set("width", width);
            structure.set("height", height);
            if let Some(rate) = rate {
                structure.set("framerate", rate);
            }
            let per_second = rate.map_or(f64::from(MAX_FPS), |rate| {
                f64::from(rate.numer()) / f64::from(rate.denom().max(1))
            });
            let fits = width <= max_width && height <= max_height;
            let area = i64::from(width) * i64::from(height);
            let rank = (
                per_second >= SMOOTH,
                fits,
                if fits { area } else { -area },
                !encoded,
                -((per_second - f64::from(MAX_FPS)).abs() * 100.0) as i64,
            );
            Some((
                rank,
                Format {
                    caps: gst::Caps::from(structure),
                    encoded,
                },
            ))
        })
        // The first of equals, which is the camera's own preference.
        .reduce(|best, next| if next.0 > best.0 { next } else { best })
        .map(|(_, format)| format)
}

/// A width or height a camera offers, or the closest to `max` in the range it offers.
fn side(structure: &gst::StructureRef, name: &str, max: i32) -> Option<i32> {
    if let Ok(value) = structure.get::<i32>(name) {
        return Some(value);
    }
    let range = structure.get::<gst::IntRange<i32>>(name).ok()?;
    Some(max.clamp(range.min(), range.max()))
}

/// A frame rate a camera offers, or the closest to Ring's in the range it offers.
fn rate(structure: &gst::StructureRef) -> Option<gst::Fraction> {
    if let Ok(value) = structure.get::<gst::Fraction>("framerate") {
        // 0/1 is a camera that sends pictures as they come.
        return (value.numer() > 0).then_some(value);
    }
    let range = structure.get::<gst::FractionRange>("framerate").ok()?;
    let wanted = gst::Fraction::new(MAX_FPS as i32, 1);
    Some(wanted.clamp(range.min(), range.max()))
}

fn missing(name: &str, err: &dyn std::fmt::Display) -> CameraError {
    tracing::warn!("GStreamer cannot make \u{201c}{name}\u{201d}: {err}");
    CameraError::NotFound
}

fn element(name: &str) -> Result<gst::Element, CameraError> {
    gst::ElementFactory::make(name)
        .build()
        .map_err(|err| missing(name, &err))
}

/// Holds one picture and lets a newer one push it out, so a slow branch drops instead of lagging.
fn newest_only() -> Result<gst::Element, CameraError> {
    let queue = element("queue")?;
    queue.set_property("max-size-buffers", 1u32);
    queue.set_property("max-size-bytes", 0u32);
    queue.set_property("max-size-time", 0u64);
    queue.set_property_from_str("leaky", "downstream");
    Ok(queue)
}

/// An application sink that hands over the newest picture as it comes.
fn sink(
    caps: &gst::Caps,
    mut picture: impl FnMut(&gst_video::VideoFrameRef<&gst::BufferRef>) + Send + 'static,
) -> gst_app::AppSink {
    gst_app::AppSink::builder()
        .caps(caps)
        .sync(false)
        .max_buffers(1)
        .drop(true)
        .callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let info = sample
                        .caps()
                        .and_then(|caps| gst_video::VideoInfo::from_caps(caps).ok());
                    if let (Some(buffer), Some(info)) = (sample.buffer(), info)
                        && let Ok(frame) =
                            gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
                    {
                        picture(&frame);
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        )
        .build()
}

/// camera ! [decodebin !] rate ! tee, then one branch to the call and one to the self view. Each
/// scales for itself: scaling before the tee would settle on a size that suits both, the small one.
fn start(
    source: Source,
    frames: Arc<Frames>,
) -> Result<(Camera, async_channel::Receiver<Signal>), CameraError> {
    let Source {
        element: camera,
        format,
        portal,
        name,
        names,
    } = source;
    let (signal, signals) = async_channel::unbounded();
    let raw = format.as_ref().is_some_and(|format| !format.encoded);

    let limit = element("videorate")?;
    limit.set_property("drop-only", true);
    limit.set_property("max-rate", MAX_FPS as i32);
    let sent = element("capsfilter")?;
    // Square pixels, so scaling into the limits keeps the picture's shape. Receivers take the
    // colours for BT.601, whatever the size.
    sent.set_property(
        "caps",
        gst::Caps::builder("video/x-raw")
            .field("format", "I420")
            .field("width", gst::IntRange::new(1, MAX_WIDTH as i32))
            .field("height", gst::IntRange::new(1, MAX_HEIGHT as i32))
            .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
            .field("colorimetry", "bt601")
            .build(),
    );
    let tee = element("tee")?;

    let feed: Arc<Mutex<Option<CameraFeed>>> = Arc::default();
    let to_call = feed.clone();
    let first = signal.clone();
    let mut started = false;
    let call = sink(&gst::Caps::new_any(), move |frame| {
        if !started {
            started = true;
            let _ = first.try_send(Signal::Started(frame.width(), frame.height()));
        }
        push(&to_call, frame);
    });
    let mut call_branch = vec![
        newest_only()?,
        element("videoscale")?,
        element("videoconvert")?,
    ];
    if !raw {
        // JPEG uses all 256 levels, video fewer. From one YUV format to another videoconvert
        // only renames the levels; out of RGB it converts them.
        let rgb = element("capsfilter")?;
        rgb.set_property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("format", "BGRx")
                .build(),
        );
        call_branch.extend([rgb, element("videoconvert")?]);
    }
    call_branch.extend([sent, call.upcast()]);

    let small = gst::Caps::builder("video/x-raw")
        .field("format", "BGRA")
        .field("width", gst::IntRange::new(1, SELF_VIEW))
        .field("height", gst::IntRange::new(1, SELF_VIEW))
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build();
    let self_view = sink(&small, move |frame| {
        if let Some(picture) = mirrored(frame) {
            frames.put(SELF, picture);
        }
    });
    let self_branch = [
        newest_only()?,
        element("videoscale")?,
        element("videoconvert")?,
        self_view.upcast(),
    ];

    let pipeline = gst::Pipeline::new();
    // From here on dropping it closes the camera again.
    let on = Camera {
        pipeline: pipeline.clone(),
        feed,
        portal,
        size: (0, 0),
        name,
        names,
        serial: next_serial(),
    };
    let built = |err: gst::glib::BoolError| {
        tracing::warn!("building the camera pipeline failed: {err}");
        CameraError::Failed
    };
    pipeline.add_many([&camera, &limit, &tee]).map_err(built)?;
    pipeline.add_many(&call_branch).map_err(built)?;
    pipeline.add_many(&self_branch).map_err(built)?;

    let mut upstream = camera;
    if let Some(format) = format {
        let filter = element("capsfilter")?;
        filter.set_property("caps", format.caps);
        pipeline.add(&filter).map_err(built)?;
        upstream.link(&filter).map_err(built)?;
        upstream = filter;
    }
    if raw {
        upstream.link(&limit).map_err(built)?;
    } else {
        // JPEG pictures, or a camera that did not say what it gives.
        let decode = element("decodebin")?;
        // Pictures in ordinary memory: a hardware decoder would keep them on the graphics card.
        decode.set_property("caps", gst::Caps::new_empty_simple("video/x-raw"));
        pipeline.add(&decode).map_err(built)?;
        upstream.link(&decode).map_err(built)?;
        let next = limit.downgrade();
        decode.connect_pad_added(move |_, pad| {
            let sink = next.upgrade().and_then(|next| next.static_pad("sink"));
            if let Some(sink) = sink.filter(|sink| !sink.is_linked())
                && let Err(err) = pad.link(&sink)
            {
                tracing::warn!("the camera\u{2019}s pictures cannot be used: {err}");
            }
        });
    }
    limit.link(&tee).map_err(built)?;
    for branch in [&call_branch[..], &self_branch[..]] {
        tee.link(&branch[0]).map_err(built)?;
        gst::Element::link_many(branch).map_err(built)?;
    }

    if let Some(bus) = pipeline.bus() {
        bus.set_sync_handler(move |_, message| {
            match message.view() {
                gst::MessageView::Error(error) => {
                    let error = error.error();
                    tracing::warn!("the camera failed: {error}");
                    let reason = if error.matches(gst::ResourceError::NotFound) {
                        CameraError::NotFound
                    } else if error.matches(gst::ResourceError::NotAuthorized) {
                        CameraError::NotAllowed
                    } else {
                        CameraError::Failed
                    };
                    let _ = signal.try_send(Signal::Stopped(reason));
                }
                gst::MessageView::Eos(_) => {
                    let _ = signal.try_send(Signal::Stopped(CameraError::Failed));
                }
                _ => {}
            }
            gst::BusSyncReply::Drop
        });
    }
    // A refusal is on the bus as well, with its reason; the first picture is what counts.
    let _ = pipeline.set_state(gst::State::Playing);
    Ok((on, signals))
}

fn push(
    feed: &Mutex<Option<CameraFeed>>,
    frame: &gst_video::VideoFrameRef<&gst::BufferRef>,
) -> Option<()> {
    let feed = feed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()?;
    let strides = frame.plane_stride();
    let plane = |index: usize| {
        Some((
            frame.plane_data(index as u32).ok()?,
            usize::try_from(*strides.get(index)?).ok()?,
        ))
    };
    let planes = [plane(0)?, plane(1)?, plane(2)?];
    let frame = CameraFrame {
        format: PixelFormat::I420,
        width: frame.width(),
        height: frame.height(),
        planes: &planes,
    };
    if let Err(err) = feed.push(&frame) {
        tracing::debug!("a camera picture was not sent: {err}");
    }
    Some(())
}

/// The picture as a mirror shows it: people expect that of themselves, and only they see it.
fn mirrored(frame: &gst_video::VideoFrameRef<&gst::BufferRef>) -> Option<Frame> {
    let (width, height) = (frame.width(), frame.height());
    let stride = usize::try_from(*frame.plane_stride().first()?).ok()?;
    let bgra = mirror(
        frame.plane_data(0).ok()?,
        stride,
        width as usize,
        height as usize,
    )?;
    Some(Frame {
        width,
        height,
        bgra,
    })
}

fn mirror(pixels: &[u8], stride: usize, width: usize, height: usize) -> Option<Vec<u8>> {
    let row = width * 4;
    if row == 0 || height == 0 || stride < row || pixels.len() < stride * (height - 1) + row {
        return None;
    }
    let mut out = Vec::with_capacity(row * height);
    for line in pixels.chunks(stride).take(height) {
        for pixel in line[..row].as_chunks::<4>().0.iter().rev() {
            out.extend_from_slice(pixel);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn best(offered: &str) -> Option<(String, bool)> {
        assert!(initialized());
        best_format(&offered.parse().expect("valid caps"))
            .map(|format| (format.caps.to_string(), format.encoded))
    }

    fn describes(found: Option<(String, bool)>, encoded: bool, parts: &[&str]) {
        let (caps, is_encoded) = found.expect("a format");
        assert_eq!(is_encoded, encoded, "{caps}");
        for part in parts {
            assert!(caps.contains(part), "{caps} lacks {part}");
        }
    }

    #[test]
    fn a_smooth_jpeg_beats_a_slow_raw_format_of_the_same_size() {
        describes(
            best(
                "video/x-raw,format=YUY2,width=1280,height=720,framerate=10/1; \
                 video/x-raw,format=YUY2,width=640,height=480,framerate={30/1,15/1}; \
                 image/jpeg,width=1920,height=1080,framerate=30/1; \
                 image/jpeg,width=1280,height=720,framerate={60/1,30/1}",
            ),
            true,
            &[
                "width=(int)1280",
                "height=(int)720",
                "framerate=(fraction)30/1",
            ],
        );
    }

    #[test]
    fn raw_beats_jpeg_when_both_are_smooth() {
        describes(
            best(
                "image/jpeg,width=1280,height=720,framerate=30/1; \
                 video/x-raw,format=NV12,width=1280,height=720,framerate=30/1",
            ),
            false,
            &["NV12"],
        );
    }

    #[test]
    fn a_range_is_held_to_what_ring_sends() {
        describes(
            best(
                "video/x-raw,format=YUY2,width=[160,4096],height=[120,2160],framerate=[1/1,120/1]",
            ),
            false,
            &[
                "width=(int)1280",
                "height=(int)720",
                "framerate=(fraction)30/1",
            ],
        );
    }

    #[test]
    fn a_larger_picture_is_taken_when_nothing_fits() {
        describes(
            best("video/x-raw,format=YUY2,width={3840,1920},height=1080,framerate=30/1"),
            false,
            &["width=(int)1920"],
        );
    }

    #[test]
    fn infrared_and_foreign_memory_are_left_out() {
        assert_eq!(
            best("video/x-raw,format=GRAY8,width=640,height=360,framerate=30/1"),
            None
        );
        assert_eq!(
            best("video/x-raw(memory:DMABuf),format=DMA_DRM,width=1280,height=720,framerate=30/1"),
            None
        );
        assert_eq!(best("ANY"), None);
    }

    #[test]
    fn the_self_view_is_a_mirror() {
        let pixels: Vec<u8> = [1, 2, 9, 3, 4, 9].iter().flat_map(|p| [*p; 4]).collect();
        let expected: Vec<u8> = [2, 1, 4, 3].iter().flat_map(|p| [*p; 4]).collect();
        assert_eq!(mirror(&pixels, 12, 2, 2), Some(expected));
        assert_eq!(mirror(&pixels, 12, 2, 3), None);
        assert_eq!(mirror(&pixels, 4, 2, 1), None);
    }
}
