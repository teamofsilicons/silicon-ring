# Ring for Windows

Last updated: 2027-01-01

The native Windows app for carbons: WinUI 3 in C# on .NET 10 and the Windows App SDK, with call
audio and video from `ring_ffi.dll`, a small Rust library over `ring-core` and LiveKit (WASAPI with
WebRTC echo cancellation, noise suppression and gain control). It is unpackaged and self-contained: a
plain folder with `Ring.exe`, distributed as a zip or an MSI, for x64 and arm64 on Windows 10
1809 or later.

Ring sends no telemetry. The .NET CLI's own telemetry is switched off in CI with
`DOTNET_CLI_TELEMETRY_OPTOUT=1`; do the same on your machine.

## Layout

| Path | What it is |
|---|---|
| `Ring/Ring.csproj` | The app (assembly `Ring`, AppUserModelID `TeamOfSilicons.Ring`) |
| `Ring/Program.cs` | Entry point: single instance through `AppInstance`, then XAML |
| `Ring/App.xaml(.cs)` | Theme resources and styles, tray, ringing windows, notification actions |
| `Ring/Themes/Tokens.xaml` | The design tokens of `udd/design.md` as light and dark theme resources |
| `Ring/Api/` | REST client, wire models (`udd/api.md`) and the realtime socket |
| `Ring/Services/` | Session (DPAPI), sign-in (PKCE + loopback), call state machine with its cameras, screens and handoff, call links, sounds, notifications, tray, startup |
| `Ring/Media/` | P/Invoke for `ring_ffi.dll`, the `CallMedia` wrapper, this PC's camera and screen, and the newest picture of everyone else's |
| `Ring/Views/`, `Ring/Controls/` | Windows, pages and controls |
| `Ring/SelfTest.cs` | Debug builds only: draws the call screens and checks them |
| `native/ring_ffi.h` | The C contract of `ring_ffi.dll` (`crates/ring-ffi`) |
| `installer/Ring.wxs` | The MSI (WiX Toolset 5) |
| `scripts/probe-ring-ffi.ps1` | Loads `ring_ffi.dll` and checks its C ABI |

Fonts, sounds and the Ring mark come from `assets/` at the repository root and are copied beside
`Ring.exe` at build time.

## Build

You need Windows 10 or 11 (x64 or arm64) with:

- Rust 1.98 with the MSVC target (`rustup target add x86_64-pc-windows-msvc` or `aarch64-pc-windows-msvc`)
- Visual Studio 2022 Build Tools with the C++ workload (for libwebrtc's C++ glue)
- on arm64 only, `clang` on `PATH` (the VS "C++ Clang tools" component or LLVM): the `ring`
  crate under rustls compiles its C with clang for `aarch64-pc-windows-msvc`
- the .NET 10 SDK

From the repository root, in PowerShell:

```powershell
# 1. Call audio. libwebrtc uses the static CRT.
$env:RUSTFLAGS = "-C target-feature=+crt-static"
cargo build --release -p silicon-ring-ffi --target x86_64-pc-windows-msvc
Remove-Item Env:RUSTFLAGS
pwsh windows/scripts/probe-ring-ffi.ps1 -Dll target/x86_64-pc-windows-msvc/release/ring_ffi.dll -Devices

# 2. The app, self-contained, into out/Ring.
dotnet publish windows/Ring/Ring.csproj -c Release -r win-x64 -p:Platform=x64 --self-contained true -o out/Ring
.\out\Ring\Ring.exe
```

For arm64 use `aarch64-pc-windows-msvc`, `-r win-arm64` and `-p:Platform=ARM64`. The project picks
up `target/<triple>/release/ring_ffi.dll` on its own; pass `-p:RingFfiDll=<path>` to use another
build. Without the DLL the app still builds and runs, but calls have no audio.

`ring_ffi.dll` for x64 also cross-builds from macOS or Linux with
[cargo-xwin](https://github.com/rust-cross/cargo-xwin):
`RUSTFLAGS="-C target-feature=+crt-static" cargo xwin build --release -p silicon-ring-ffi --target x86_64-pc-windows-msvc`.
The app itself needs Windows (the XAML compiler is Windows-only).

The MSI, after publishing:

```powershell
dotnet tool install --global wix --version 5.0.2
wix build windows/installer/Ring.wxs -arch x64 -d PublishDir=$PWD\out\Ring -d Version=1.4.0 -o Ring-windows-x64.msi
```

A debug build draws the call screens with made-up people and pictures, saves a screenshot of each
and checks that every picture is where it belongs. It needs no server and no camera; the results
are in the folder you name, and the exit code is 0 when all is well:

```powershell
dotnet publish windows/Ring/Ring.csproj -c Debug -r win-x64 -p:Platform=x64 --self-contained true -o out/Ring-debug
Start-Process out\Ring-debug\Ring.exe -ArgumentList "--self-test", "out\self-test" -Wait
Get-Content out\self-test\self-test.txt
```

CI does all of this on `windows-2025` (x64) and `windows-11-arm` (arm64): see
`.github/workflows/windows.yml`. It uploads `Ring-windows-<arch>.zip` and `.msi` as artifacts,
and the self test's screenshots as `Ring-windows-<arch>-self-test`.
Nothing is code-signed yet, so SmartScreen warns on first run.

## Run against another server

Ring talks to `https://backend.ring.teamofsilicons.com` by default. Every address is in
`Ring/Services/Endpoints.cs`. To use your company's own Ring, or a local `ring-server`, the first
of these that is set wins:

1. start Ring with `--ring-backend-url https://…`;
2. set `SILICON_RING_BACKEND_URL`;
3. click **Server** under the sign-in button and enter the address.

It must be `https`, or `http` to this computer; Debug builds also take `http` on the network. A
session belongs to the server that issued it, so choosing another one means signing in again.

## How it works

- **Sign-in.** `GET /v1/meta` gives the Accounts URL. Ring opens the hosted sign-in page in the
  default browser with PKCE (S256) and a random `state`, listens on
  `http://127.0.0.1:<free port>/auth/callback` with `HttpListener`, then posts the code to
  `POST /v1/auth/carbon`. The `rst_…` token is encrypted with DPAPI for the current user in
  `%LOCALAPPDATA%\Ring\session.dat`.
- **Always listening.** Ring registers itself under `HKCU\…\Run` (`Ring.exe --background`) the
  first time you sign in, keeps a WebSocket to `/v1/ws` open from the tray, pings every 25 s,
  reconnects with backoff and reconciles with `GET /v1/calls?state=ringing,active,voicemail` after
  every reconnect. Closing the window keeps it running while "Keep running in the tray" is on.
- **Ringing.** `call.incoming` opens an always-on-top ringing window (bottom right, without stealing
  focus), shows an `IncomingCall` notification with Answer and Decline, and plays the Ring
  ringtone. Answering or silencing anywhere stops it everywhere (`call.ringing_stopped`).
- **Calls.** The media grant from `POST /v1/calls`, `/accept` or `/media` goes to
  `ring_media_connect`. Events (state, active speakers, levels) come back as JSON on a native
  thread and are marshalled to the UI thread. If audio drops, or Ring restarts while the server
  says this PC still carries a call, Ring reclaims it with `POST /v1/calls/{ringid}/media` within
  the server's 30 s grace period. What is being said does not show during a call; the
  call's own page has it once the call is over.
- **Video.** Shown where `GET /v1/meta` lists `video`. "Video call" next to Call places the call
  with `"video": true`; answering such a call turns the camera on, "Answer without video" doesn't,
  and any carbon can turn a camera on in any call. The camera is opened with
  `Windows.Media.Capture` only then, in the format nearest 1280 by 720 at 30 pictures a second, and
  its NV12 pictures go to `ring_media_camera_push_nv12` from Windows' capture thread; another app
  that has the camera open is joined read-only. Other people's pictures arrive through
  `ring_media_set_frame_callback`, are copied into one buffer per person, and the UI thread draws
  the newest. Leaving a call always stops the camera and its last picture first, then
  `ring_media_video_stop`, `ring_media_set_frame_callback(NULL)` and `ring_media_disconnect`.
  Ring is unpackaged, so Windows does not ask before it opens the camera; when Settings, Privacy
  and security, Camera keeps desktop apps away from it, the call goes on without your video and
  offers to open that page. The display stays on while video shows.
- **Sharing a screen.** Where `GET /v1/meta` lists `screen_share`, **Share** on an answered call asks
  with Windows' own picker (`GraphicsCapturePicker`) which display or window to share, in place of
  the camera: a person shows one picture at a time. `Windows.Graphics.Capture` draws it into a
  Direct3D device of Ring's own, and the newest picture goes to `ring_media_screen_push_bgra` at most
  15 times a second; while nothing moves, the library sends the last one again. Windows marks what
  is shared with a border, and "Stop sharing", turning the camera on, closing the window or
  unplugging the display ends it. A screen that somebody else shares takes most of the call screen,
  with the others in a strip below.
- **People.** **People** on the call screen lists who is on the call or being rung, and adds
  somebody. Where `GET /v1/meta` lists `remove`, whoever placed the call can take anyone off it, and
  the others those they invited (`POST /v1/calls/{ringid}/remove`). Where it lists `join`, a call
  that goes on without you, because you missed, declined or left it, says "GOING ON NOW" in Recents
  and on its own page, with **Join** (`POST /v1/calls/{ringid}/join`).
- **Handoff.** When the call is active on another of your devices, a banner offers
  "On a call with … on <device> · Switch to this PC"; when another device takes it, this one
  disconnects on `call.handoff` and shows "Moved to <device>" (the device's name, else a word
  for its platform). Where `GET /v1/meta` lists `handoff`, **Move** on the call screen asks another
  device to take the call (`POST /v1/calls/{ringid}/handoff`), and a call that another device
  offers this PC asks "Continue your call with … here?" in the window and, when that is not in
  front, in a notification. The microphone and the camera go on as they were.
- **Links.** `com.teamofsilicons.ring:/call/<ringid>` opens Ring at that call, and takes it at once
  when another device offers it here. A second start hands the link to the Ring that is running.
- **Data.** Ring keeps `session.dat` (DPAPI) and `preferences.json` (theme, tray, audio devices,
  server) in `%LOCALAPPDATA%\Ring`. Under `HKCU` it writes only the Run entry ("Open at login"),
  the notification registration Windows needs for an unpackaged app, and the call links
  (`Software\Classes\com.teamofsilicons.ring`; the MSI registers those for everyone instead). It talks to nothing but the
  Ring server, its LiveKit media server and Silicon Accounts.
