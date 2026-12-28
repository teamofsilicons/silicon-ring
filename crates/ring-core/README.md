# ring-core

Last updated: 2026-12-26

The Rust client for Ring. The `ring` CLI uses it for the API only; the Linux app and `ring-ffi` (Windows) also
use it for the sound and the cameras of a call. The Apple, Android and web clients have their own code.

## How it works

| File | What it does |
|---|---|
| `src/client.rs` | `Client`: one method for every address in [`udd/api.md`](../../udd/api.md), with typed answers and errors |
| `src/events.rs` | the live connection (`/v1/ws`), with pings and reconnecting |
| `src/auth.rs` | sign-in for desktop apps: PKCE, and a small local listener that the browser returns to |
| `src/tls.rs` | the shared TLS settings |
| `src/media.rs` | joining a call: one microphone sent, everybody else played, echo cancellation, choosing devices |
| `src/video.rs` | one camera sent, the others handed over as pictures ready to draw |

`media.rs` and `video.rs` exist only with the `media` feature, which brings in LiveKit and libwebrtc. The CLI
leaves it off and stays a small program.

## Run and test

```sh
cargo check --locked -p silicon-ring-core                    # API only
cargo test  --locked -p silicon-ring-core --features media   # with sound and video; downloads libwebrtc once
```

## Settings and addresses

It reads no environment variables. The default address comes from `crates/ring-proto/src/endpoints.rs`, and
the program using the crate may pass another. Only `https` is accepted, except for this computer and
private networks.

## Where data is kept

Nowhere. The caller stores the session token.

## Things that surprise people

- A network error on a change (placing a call, for example) does not say whether the server did it. Retry with
  the same idempotency key.
- After a reconnect, missed events are not sent again. Ask `GET /v1/calls` for what is live.
- The app owns the camera and the drawing; this crate only converts and sends pictures.
- The desktop apps do not send the first words said before the sound connects, as the phones and the web do.
