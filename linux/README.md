# Ring for Linux

Last updated: 2027-01-01

The native Linux app for Silicon Ring: Rust, GTK4 (`gtk4` 0.11) and libadwaita (0.9), on top of
`ring-core` (HTTP API, realtime WebSocket, LiveKit call audio through libwebrtc's PulseAudio/ALSA
device module with echo cancellation). App id `com.teamofsilicons.Ring`, binary `ring-desktop`.
Ring sends no telemetry.

This directory is its own Cargo workspace (not a member of the root workspace).

## What it does

- **Sign in** with Silicon Accounts in the system browser (`gtk::UriLauncher`, which goes through
  the OpenURI portal under Flatpak): PKCE plus a loopback redirect on `127.0.0.1:<random port>`
  (`ring_core::auth::LoopbackReceiver`), then `POST /v1/auth/carbon`. The session token is stored
  with the Secret Service through oo7 (GNOME Keyring, KWallet, or the secret portal when
  sandboxed), and falls back to `~/.config/com.teamofsilicons.Ring/session.json` (mode 0600)
  when no keyring is reachable.
- **Always listening.** While signed in the app holds itself open, so closing the window keeps
  the realtime connection (and ringing) alive. "Open at login" writes
  `~/.config/autostart/com.teamofsilicons.Ring.desktop` (`ring-desktop --background`), or asks the
  Background portal under Flatpak. The first sign-in turns it on, as the other desktop apps do;
  both are switches in Settings, and a later choice there is kept.
- **Incoming calls** open an urgent ringing window (the ink "moment" screen; on X11 the urgency
  hint is set) with Accept, Decline (first press reveals reasons and a text box, second press
  declines without one) and Silence, play `ringtone.wav`, and post a notification with Answer and
  Decline: through the XDG Notification portal (`call.incoming` category, urgent priority, call
  button purposes) with `gio::Notification` as the fallback. Both use the same app actions.
  Accept is not the default button, so a stray Enter typed into another window cannot answer.
- **Calls**: the dialer looks people up live (`GET /v1/accounts/{ref}`) and lists recent people;
  the outgoing screen plays `ringback.wav`; the call screen shows a timer, participants with a
  speaking pulse (from LiveKit active speakers matched to `media_identity`), mute with a level meter,
  the microphone and speaker in use (see Limitations), add person, and hang up. What is being said
  does not show during a call; its details have it once the call is over. Voicemail recording shows
  "Leave a message after the beep" and a Done button. Calls on another of your devices show "On a call
  with … on iPhone · Switch to this computer" (`POST /calls/{ringid}/media`); a call moved away shows "Moved to …" (the
  device's name, else a word for its platform). If Ring restarts mid-call while the server says
  this computer still carries the call, it rejoins it the same way within the 30 s grace period.
- **Video**, when the server's `GET /v1/meta` lists `video`: "Video call" next to
  every Call button (for a silicon only when `silicon_video` is listed too), "is video calling" with "Answer without video" in the ringing
  window and its notification, and a camera button next to mute while someone who can see it is on
  the call or ringing. With a silicon on the call, a line says whether it sees the video. With a camera on, everyone is a tile (`src/ui/stage.rs`; people without a camera show
  their avatar). Somebody's shared screen takes the place of their camera, shows whole and takes
  most of the room, with the others in a strip below. The mirrored
  self view can be dragged to another corner. The screen stays on while video shows. Video is never
  recorded. Without video
  the call screen is the one above.
- **Share**, when the server lists `screen_share`: your screen or one window in place of your camera,
  chosen in the desktop's own dialog (`src/screen.rs`, below). A banner says so and stops it, as the
  desktop's own control does. It goes on while Ring's window is closed to the background.
- **People** lists who is on the call or being rung, with Remove (or Stop) for those you may take off
  it when the server lists `remove`, above the dialer that adds people.
- **Join**, when the server lists `join`: a call that goes on without you, because you missed it,
  declined it or left, says "Going on now" in Recents and in its details, with Join in place of Call.
- **Moving calls.** "Move call" on the call screen lists the account's other devices and asks the
  chosen one (`POST /v1/calls/{ringid}/handoff`); the call stays here until it is taken there. A
  call offered to this computer shows "Continue your call with … here?", and a notification with
  Take call and Not now when Ring isn't in front. A call that moves here keeps being muted, and its
  camera on, as it was.
- **Links.** `com.teamofsilicons.ring:/call/<ringid>` (the desktop entry's `MimeType`, opened
  through GApplication) takes the call when it is offered to this computer, else shows it, with
  "Switch to this computer" when another of your devices is on it.
- **Recording notice** (as on Apple 1.0.1): after sign-in, and before placing, joining, answering in
  the ringing window or switching a call here until this computer agrees, a dialog says that calls
  are recorded and transcribed, by whom, and links the privacy policy ("Agree and continue" is
  Enter, "Not now" is Esc and cancels the action). A call answered from the notification first
  joins with the microphone muted before it is published and the mute control locked; the notice
  shows over it, agreeing turns the microphone on, "Not now" hangs up. The answer is kept per
  device in `settings.json`; signing out only forgets a "Not now". The call screen shows
  "Recorded · Transcribed".
- **Recents** (call details with a timeline, decline reasons, the transcript and the recording),
  **Voicemail** (unread dots, inline playback, a detail dialog with a scrubber and Call back) and
  **Settings** (account, this device's name and "Ring on this device", devices with sign-out,
  voicemail and greetings, appearance, open at login, keep running in the background, about,
  sign out). Recordings and voicemail are downloaded to a private cache file and played with
  `gtk::MediaFile`.

The look follows `udd/design.md`: Ring's tokens (warm paper and ink, the blue accent, beige
selection, status colours) are fed into libadwaita's own colour slots, so every widget keeps its
native behaviour; the brand fonts are loaded app-locally through fontconfig
(`FcConfigAppFontAddDir`) and used for UI text (BDO Grotesk), names and titles (Hedvig Letters
Serif) and pixel labels and timers (Geist Pixel Square).

## Layout

| Path | What |
|---|---|
| `src/main.rs` | GApplication setup and command-line options |
| `src/app.rs` | The controller: session, realtime events, call state, media |
| `src/app/video.rs`, `src/app/handoff.rs` | Its camera and shared screen, and moving calls and links |
| `src/camera.rs`, `src/screen.rs`, `src/frames.rs` | Capturing the camera and the screen with GStreamer, and handing pictures to the main loop |
| `src/runtime.rs` | The Tokio runtime and the bridge to the GLib main loop |
| `src/ui/` | Screens: window, home, recents, voicemail, settings, call, stage (video), handoff, incoming, dialer, people, share, details, player |
| `src/style.rs`, `src/fonts.rs` | Design tokens and app-local fonts |
| `src/secret.rs`, `src/notify.rs`, `src/autostart.rs`, `src/sound.rs` | Platform integration |
| `data/` | Desktop entry, AppStream metainfo, D-Bus service, the symbolic icons |
| `package.sh` | Builds a `.deb` and an AppImage |
| `docker/Dockerfile` | A build environment (Debian trixie, GTK 4.18, clang 21) for building from macOS |

Fonts, sounds and the app icon come from the repository's `assets/` and are copied in by
`package.sh`. A development build finds them in the repository instead.

## Camera

`src/camera.rs` captures with GStreamer. It asks the XDG Camera portal for a PipeWire connection
when there is one (always under Flatpak; otherwise only with GStreamer's PipeWire plugin), and else
opens what `GstDeviceMonitor` finds, which is Video4Linux on most desktops. It picks the smoothest
format up to 1280x720, raw or JPEG, because many cameras give 720p only as JPEG. One branch goes to
the call as BT.601 I420 at 30 frames a second at most, one makes the self view. Pictures arrive on
other threads; `src/frames.rs` keeps only the newest of each person for the main loop to draw.

Only GStreamer's core and base libraries are linked, which GTK's media backend brings along anyway.
Plugins are looked up when a camera is turned on (`videoconvert`, `videoscale` and `videorate` from
plugins-base, `v4l2src` and JPEG from plugins-good, `pipewiresrc` from PipeWire). Without them, or
without a camera, Ring says "Ring can't find a camera" and the call goes on.

The camera is on only while Ring's window is open: closing the window to the background pauses it,
and opening the window brings it back.

Debug builds read `RING_TEST_CAMERA` instead of using a camera: a `videotestsrc` pattern (`smpte`,
`ball`), `jpeg` (a camera that only gives JPEG), `none` or `denied`.

## Sharing the screen

`src/screen.rs` asks the XDG ScreenCast portal, which shows the desktop's own dialog for a screen or a
window and hands over the pictures through PipeWire (GNOME, KDE, wlroots; always under Flatpak). X11
desktops without that portal (XFCE, Cinnamon, MATE) let Ring capture a monitor with `ximagesrc`, and
Ring asks first (`src/ui/share.rs`). Elsewhere Ring says that the desktop doesn't let it.

The newest picture waits for its turn, 15 times a second, so the last change always goes out. A
window that comes as a part of a larger picture (`GstVideoCropMeta`, as GNOME gives them) is cut out.
ring-core scales the picture to 1920x1080 at most and sends it again about once a second while nothing
changes.

Debug builds read `RING_TEST_SCREEN` instead of asking: a `videotestsrc` pattern, `x11` (skip the
portal), `none` or `cancel`.

## Building

Requirements: Rust 1.98, GTK ≥ 4.14 and libadwaita ≥ 1.5 development files, clang and lld 21 or
newer (libwebrtc ships Chromium's hermetic libc++, which webrtc-sys only accepts from a recent
clang; `.cargo/config.toml` links with `clang -fuse-ld=lld`, because GNU ld takes many minutes
to link libwebrtc). On Ubuntu 24.04:

```sh
sudo apt install pkg-config libgtk-4-dev libadwaita-1-dev libdbus-1-dev libpulse-dev \
  libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  libgtk-4-media-gstreamer gstreamer1.0-plugins-base gstreamer1.0-plugins-good
# clang/lld 21 from apt.llvm.org, then make `clang`, `clang++` and `ld.lld` point at them
cd linux && cargo build --release
```

From macOS, build inside colima (arm64 Linux):

```sh
docker build -t ring-linux-build linux/docker
docker run --rm -v "$PWD":/src -v ring-linux-cargo:/usr/local/cargo/registry \
  -v ring-linux-target:/target -e CARGO_TARGET_DIR=/target -w /src/linux \
  ring-linux-build cargo build --release
```

## Running

```sh
ring-desktop                    # Team of Silicons' own Ring
ring-desktop --ring-backend-url URL                  # another Ring server
SILICON_RING_BACKEND_URL=URL ring-desktop            # same
ring-desktop --background       # start hidden (what autostart runs); exits if not signed in
ring-desktop --new-call         # open the dialer
ring-desktop com.teamofsilicons.ring:/call/<ringid>   # open a call, as a link does
ring-desktop --audio-devices    # list the microphones and speakers libwebrtc can open
ring-desktop --media-plugins    # list the GStreamer plugins behind the sounds, the camera and the screen
RUST_LOG=ring_desktop=debug ring-desktop
```

Every address is in `crates/ring-proto/src/endpoints.rs`. The server's `/v1/meta` names the pages of Ring and
of Accounts.

Under Xvfb, set `GSK_RENDERER=cairo` to take screenshots (`xwd` cannot see GL-rendered frames
there). Logs go to stderr only and never contain tokens or conversation text. Preferences live in
`~/.config/com.teamofsilicons.Ring/settings.json`; downloaded voicemail and recording audio is
cached in `~/.cache/com.teamofsilicons.Ring/audio` only while it plays.

## Packaging

```sh
linux/package.sh                # cargo build --release, then .deb (+ AppImage when a tool is found)
linux/package.sh --no-build     # package an existing build
```

Outputs go to `linux/dist/`. The `.deb` is built with `dpkg-deb` and gets its library
dependencies from `dpkg-shlibdeps`. The AppImage bundles GTK4 and libadwaita with `linuxdeploy`
and `linuxdeploy-plugin-gtk`, then packs it with `appimagetool` (set `LINUXDEPLOY`,
`LINUXDEPLOY_PLUGIN_GTK` and `APPIMAGETOOL`; `patchelf` must be installed). `fetch-tools.sh` fetches
these three in a fixed version and checks them. `package.sh` puts
GTK's, libadwaita's and AppStream's libraries back unmodified after linuxdeploy, because its
patchelf pass moves the resources they embed and GTK then aborts at start-up. With
`appimagetool` alone it builds an AppImage that uses the system's GTK4 and libadwaita.

GStreamer refuses plugins of a newer version than its core library, and hosts have any version, so
the AppImage also bundles the plugins behind the sounds, the camera and the screen (`GST_PLUGINS` in
`package.sh`), the scanner that loads them, the libraries they need and their licences. The hook
`ring.sh` points GStreamer at those alone, with a registry of their own in Ring's cache that starts
empty each time. `package.sh` fails when one of them does not load from the finished AppDir. The
hook also names GLib's helper for opening links, for systems without a desktop portal.

`.github/workflows/linux.yml` builds, starts the app headless once (with a virtual PulseAudio for
`--audio-devices`), packages both formats and starts the AppImage, on `ubuntu-24.04` (x86_64)
and `ubuntu-24.04-arm` (aarch64).

Installed files: `/usr/bin/ring-desktop`, the desktop entry, metainfo, D-Bus service, hicolor
icons, and `/usr/share/com.teamofsilicons.Ring/{fonts,sounds}`.

## Limitations

- **Audio devices.** Calls use the system's default microphone and speaker. WebRTC's PulseAudio
  and ALSA device modules give devices no id, and LiveKit's `PlatformAudio` selects devices only
  by id, so the in-call Audio menu shows the defaults and points to the system sound settings
  (PipeWire and PulseAudio can also move Ring's streams there while a call runs). If a backend
  ever reports ids, the same menu becomes a picker.
- **Always on top.** GTK4 cannot keep a window above others, so the ringing window asks for
  attention instead (the X11 urgency hint; on Wayland the compositor decides). The notification's
  Answer and Decline buttons work either way.
- **AppImage sounds and camera.** The AppImage uses only the GStreamer plugins it bundles, never the
  host's, which are for the host's version of GStreamer. It bundles `libpulse` too, which works
  with other versions of PulseAudio and with PipeWire. `libpipewire` is the host's, because it loads
  the host's modules; without it cameras are opened directly instead of through the portal, and
  a screen can only be shared on X11.
- **AppImage links.** Links to a call open in the AppImage only once its desktop entry is installed
  (by AppImageLauncher or a similar tool).
- **Camera and minimised windows.** GTK doesn't say reliably whether a window is minimised or
  covered, so the camera stays on then. Closing the window to the background turns it off.
- **AppImage host libraries.** Like every linuxdeploy AppImage it leaves out the libraries on the
  AppImage exclude list (fontconfig, HarfBuzz, FreeType, X11, EGL, …), which every desktop
  already has; a bare container without them cannot start it.
