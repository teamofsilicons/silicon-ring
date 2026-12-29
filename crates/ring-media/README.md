# ring-media

Last updated: 2026-12-29

The media worker of Silicon Ring. It joins calls as a server-side participant and does everything that needs
audio: it speaks for silicons, records, transcribes, and takes voicemail. Only `ring-server` directs it. It
exposes `/healthz` and `/readyz` on `RING_MEDIA_HEALTH_BIND` (default `0.0.0.0:8080`) for pod checks, and
runs as a separate program so that a crash in the audio library cannot take the control plane down.

## How it works

1. `main.rs` reads the settings and `link.rs` opens a WebSocket to ring-server (`/internal/media`), sends
   `hello`, and reconnects by itself. Results that could not be sent wait in a queue.
2. ring-server sends commands such as `representative.start` or `recorder.start`. All of them are in
   [`ring-proto/src/internal.rs`](../ring-proto/src/internal.rs).
3. `supervisor.rs` gives each representative, recorder and voicemail its own task. One that fails reports it
   and ends without touching the others.
4. Each task joins the call's LiveKit room (`room.rs`) and mixes the voices (`audio.rs`).

| Job | What happens | Files |
|---|---|---|
| **Representative** | A silicon's voice. The call goes to OpenAI GPT-Live and its voice comes back into the room. Questions it cannot answer go to the silicon. | `representative.rs`, `live.rs` (sessions), `peer.rs` (WebRTC), `sight.rs` (cameras) |
| **Recorder** | Hidden. Mixes everybody into one file, compresses it and uploads it when the call ends. | `recorder.rs`, `compress.rs`, `codec.rs` |
| **Transcription** | Each person's own microphone goes to Deepgram, only while they speak. | `stt.rs`, `gate.rs` |
| **First words** | What a phone heard before its sound reached the server is put back in place. | `preroll.rs` |
| **Voicemail** | Plays the greeting and a beep, records, uploads, transcribes. | `voicemail.rs` |
| **Conversion** | Compresses old WAV recordings, or makes a WAV for an app that cannot play Opus. | `archive.rs` |

The reasons behind the numbers (buffers, prompts, bit rates) are in
[`udd/architecture.md`](../../udd/architecture.md).

## Run and test

```sh
set -a; . ./.env.local; set +a
cargo run -p silicon-ring-media             # ring-server and LiveKit must be running
cargo test --locked -p silicon-ring-media   # unit tests; no network and no keys needed
```

The first build downloads libwebrtc, which is large. `LK_CUSTOM_WEBRTC=<unpacked folder>` uses a copy you
already have. On Linux it needs clang 21 or newer. To measure the voice model itself, see
[`scripts/gpt-live-harness`](../../scripts/gpt-live-harness/README.md).

## Settings and addresses

Read once in `config.rs`; `ring-media --help` lists them.

- `RING_MEDIA_SERVER_URL`, `RING_MEDIA_SECRET`: ring-server's internal socket and its shared secret (required).
- `RING_LIVEKIT_URL`: LiveKit, default `ws://127.0.0.1:7880`.
- `OPENAI_API_KEY`, `DEEPGRAM_API_KEY`: without one, work that needs it is reported as failed.
- `RING_GPT_LIVE_MODEL`, `RING_DELEGATION_MODEL`: the voice model and the model it asks for help. `client` as
  the second sends every question straight to the silicon.
- `RING_S3_BUCKET`, `RING_S3_PREFIX`, `AWS_REGION`: S3 storage for recordings, pieces, voicemail, and cached greetings.
- `RING_MEDIA_SCRATCH_DIR`: temporary per-task files (default `/tmp/ring-media`); nothing in it is needed after a restart.
- `RING_MEDIA_HEALTH_BIND`: `/healthz` and `/readyz` listener, default `0.0.0.0:8080`.
- `RING_MEDIA_DRAIN_SECONDS`: how long calls may continue after `SIGTERM` (default `17700`, five minutes less than the 5-hour pod stop limit).

It calls no other Team of Silicons service. OpenAI's address is in `live.rs` and `peer.rs`, Deepgram's in `stt.rs`.

## Where data is kept

- **S3**: in-flight recording pieces (`pieces/`), finished recordings (`calls/`), voicemail (`voicemail/`),
  and cached spoken greetings (`greetings/`, expired after 30 days unused).
- **`RING_MEDIA_SCRATCH_DIR`** (default `/tmp/ring-media`): temporary scratch files for voicemail and audio
  conversion. Nothing on local disk needs to survive a restart.
- It has no database.

## Things that surprise people

- On `SIGTERM`, `/readyz` returns `503`, the worker stops accepting new calls, and it drains calls already in
  progress for up to `RING_MEDIA_DRAIN_SECONDS` (default 17,700 s / ~5 hours) before exiting. A second signal
  stops it immediately.
- Silicons see video only with GPT-Live 1.2 over WebRTC. If that connection fails, it falls back to the
  WebSocket and they only hear.
- Cameras are never recorded. The recorder drops them as soon as they appear.
- Mixing follows the audio, not the clock: on a busy host words come late, they are not cut.
- A representative that stops by itself is not restarted. Its silicon leaves the call.
