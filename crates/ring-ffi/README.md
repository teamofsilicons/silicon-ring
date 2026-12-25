# ring-ffi

Last updated: 2026-12-26

The sound and video of a call for the Windows app, as `ring_ffi.dll`. The app is C# and loads this library,
which wraps [`ring-core`](../ring-core)'s `media` feature in plain C functions. Nothing else uses it.

## How it works

Everything is in `src/lib.rs`. The contract, with the rules for memory and threads, is
[`windows/native/ring_ffi.h`](../../windows/native/ring_ffi.h). On the C# side it is `windows/Ring/Media/`.

1. `ring_media_connect` returns a handle at once and joins the room in the background.
2. What happens on the call (connected, who speaks, levels, errors) comes to the callback as JSON text.
3. `ring_media_set_muted`, the device functions and `ring_media_camera_*` change the call. Pictures of other
   people arrive through `ring_media_set_frame_callback`.
4. `ring_media_disconnect` ends it and frees the handle.

## Run and test

```sh
cargo check --locked -p silicon-ring-ffi     # any system
```

Building the DLL and checking its functions with `probe-ring-ffi.ps1` is described in
[`windows/README.md`](../../windows/README.md). GitHub does both in `.github/workflows/windows.yml`. It has no
unit tests.

## Settings, addresses and data

None. The app passes the address and token of the room, which it got from ring-server.

## Things that surprise people

- Callbacks arrive on the library's own threads. The app must move to its window's thread itself.
- Text returned by the library must be freed with `ring_string_free`.
- The DLL must be built with the static C runtime (`-C target-feature=+crt-static`), because libwebrtc is.
- Without the DLL the Windows app still starts, but calls have no sound.
- Changing a function means changing the header and the C# declarations in the same commit.
