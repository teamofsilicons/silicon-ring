# Silicon Ring architecture

## Components

```
                    ┌──────────────────── EC2 (us-west-1, Elastic IP 13.57.4.48) ────────────────────┐
 carbons ─HTTPS/WSS─►  Caddy :443                                                                     │
 (native/web)       │   backend.ring.teamofsilicons.com  /rtc*        → livekit-server :7880         │
                    │                                    *            → ring-server :8765            │
 carbons ─UDP/TCP──►  livekit-server  7881/tcp (ICE-TCP), 7882-7892/udp (ICE), 3478/udp (TURN)        │
 silicons ─HTTPS───►│                                                                                 │
 (ring CLI)         │  ring-server (control plane, SQLite)  ◄──internal WS──►  ring-media             │
                    │    accounts · calls · invitations · push · Ting · history │  representatives    │
                    │                                                           │  recorder           │
                    │                                                           │  voicemail player   │
                    │                                                           │  Deepgram STT       │
                    └───────────────────────────────────────────────────────────┴─────────────────────┘
   Vercel      → ring.teamofsilicons.com: the web app's pages only. The browser calls
                 backend.ring.teamofsilicons.com itself; the backend serves no pages
   ring-server → Silicon Accounts (sign-in, lookups, proofs), Ting (silicon notifications),
                 APNs (VoIP + alert), FCM v1, Web Push (VAPID)
   ring-media  → LiveKit (as server participants), OpenAI GPT-Live, Deepgram, S3
```

### ring-server (`crates/ring-server`, Rust, axum)
- Owns all state in SQLite, which runs in WAL mode under `RING_DATA_DIR`. There is one table per entity: accounts, sessions/devices, calls, participants, invitations, transcript entries, delegations, voicemails, settings, context approvals, outbox, idempotency and webhook events.
- Serves the HTTP API and the realtime WebSocket (`/v1/ws`). Events are fanned out through in-memory broadcast channels, one per account.
- Runs the call state machine. Each call has a per-call lock, and there is no global mutex.
- Mints LiveKit access tokens with `livekit-api`. Creates and deletes rooms and removes participants through LiveKit's RoomService on loopback. Receives LiveKit webhooks at `/internal/livekit/webhook`.
- Directs ring-media over a loopback WebSocket (`/internal/media`, shared secret). It starts and stops representatives, the recorder and voicemail sessions, and receives transcript, delegation, recording and voicemail results back.
- Integrates with Silicon Accounts as a confidential client using the `ring` app secret: SLT and code exchange, introspection, lookups, webhooks and proofs.
- Sends Ting notifications to silicons through a transactional outbox, using an App verification proof.
- Sends push notifications: APNs VoIP to iOS/iPadOS (CallKit), APNs alert to macOS, FCM high-priority data to Android, and Web Push to browsers. It also sends a cancel push when ringing stops.

### ring-media (`crates/ring-media`, Rust, LiveKit Rust SDK)
- A separate process, so that a libwebrtc failure can never drop signalling. It connects to ring-server's internal WebSocket and to LiveKit at `ws://127.0.0.1:7880`.
- **Representative.** There is one per silicon participant. It joins as `rep:{uuid}` and subscribes to every other audio track, keeping only the authoritative device of each carbon. It mixes them to 24 kHz mono for GPT-Live and publishes GPT-Live's audio as its own track.
  - It talks to GPT-Live-1.2 over a WebRTC connection of its own (`peer.rs`: SDP to `POST https://api.openai.com/v1/live/sessions`, events on the `oai-events` data channel), because GPT-Live takes video only that way. When that connection can't be made, or the model can't see, it uses the WebSocket at `wss://api.openai.com/v1/live/sessions` and only hears. Voicemail and greetings are spoken over the WebSocket.
  - WebRTC runs in real time, so nothing may wait in it: pauses are cut short while the call's audio is behind (after a pre-roll, say), told from speech by the call's own background noise, and GPT-Live's silences are left out of its voice.
  - It sees the cameras whose participant carries the attribute `silicon_video` (`sight.rs`): every 500 ms their latest frames become one H.264 picture of up to 1280×720, with a tile for each when there are several (up to nine). A `thinking` note says whose camera is where whenever that changes. No camera on means no video sent.
  - Delegations, start text, roster changes ("X joined", "X left") and thinking/commentary messages are relayed through GPT-Live events.
  - GPT-Live delegates to an OpenAI model through Responses delegation (`RING_DELEGATION_MODEL`, default `gpt-6.1-terra`, reasoning effort medium), with OpenAI's hosted `web_search` and `code_interpreter` and two functions, `ask_silicon` and `end_call`. Each `ask_silicon` call becomes a Ring delegation (`dlg_` plus the call id, its question as the request). The silicon's commentary on it is returned as the function's result (`response.item.create` with `function_call_output`), and the backend continues (`response.create`) once every call it is waiting on has a result. Commentary without a delegation id answers every waiting call. Thinking, and commentary when nothing waits, go to GPT-Live with no delegation id (Responses delegation accepts none), and to the backend as a message, held while it waits on a call. A call still unanswered at the 35 s follow-up gets "no answer yet" as its result. A new GPT-Live session drops the old backend's calls. `RING_DELEGATION_MODEL=client` restores client delegation, where every delegation goes to the silicon.
  - `end_call` hangs up for the silicon. GPT-Live says goodbye and delegates ending the call once everyone has said goodbye or someone asks to hang up, and the backend may also end it when the silicon tells it to. The representative waits until its voice has been quiet for 1.2 s with nothing left to play (at most 10 s), then sends `representative.hangup`, and ring-server takes the silicon off the call as if it had run `ring call leave`. The backend is not run again after `end_call`, so nothing more is said.
  - A delegation with no commentary gets a "still checking" prompt at 12 s and a "will follow up" prompt at 35 s. Thinking restarts the clock. Commentary clears it for that delegation and every earlier one, as does commentary with no id or a new GPT-Live session. A prompt names what was asked. It waits until GPT-Live has been quiet for 1.5 s and the silicon's last commentary is at least 10 s old, because a prompt that lands mid-reply can displace an answer that has just arrived. At most one prompt goes out every 10 s, oldest delegation first; other delegations due within that window are covered by the same prompt.
- **Recorder.** A hidden participant `ring:recorder`. It subscribes to all audio, mixes it to a 48 kHz mono WAV on disk, and when the call ends compresses that and uploads it to S3 (see [Stored audio](#stored-audio)). 48 kHz is the rate Opus decodes at, so nothing a microphone sent is resampled away.
  - It joins with a separate subscriber connection. On LiveKit's single peer connection, every new track waits for the participant to renegotiate, and the SDK debounces that by 150 ms unless the participant may publish, which the recorder may not. With its own subscriber connection, LiveKit offers each new track itself and forwards it within about 20 ms of its first packet, instead of about 170 ms.
  - When a track goes away (or the call ends), the recorder logs its `audio reception`: codec, seconds and average bitrate received, packets received (50 a second without DTX) and lost, network jitter, libwebrtc's jitter-buffer delay, the share of audio it concealed, how much it time-stretched, and the mixer's own `late_ms`/`trimmed_ms`/`dropped_ms`. Concealment and stretching happen before the mixer, so this tells a lossy network or sender apart from a struggling server. Voicemail sessions log the same.
- **STT.** Each carbon's authoritative track is streamed to Deepgram live (`nova-3`, `language=multi`) as 48 kHz Opus at 48 kbit/s, 1/16 of the PCM it replaced. Only speech is sent (`gate.rs`): WebRTC's voice detector opens the gate, half a second before the first word included, and 1.5 s of quiet closes it with Deepgram's `Finalize`; a `KeepAlive` holds the connection meanwhile. Times in the transcript are the call's, not the stream's. Both Deepgram requests (live and prerecorded) send `mip_opt_out=true`, so Deepgram does not keep call audio for model improvement. Speakers are attributed exactly, one track per person. A silicon's speech text comes from its representative's output transcript.
- **Pre-roll.** A track reaches ring-media only after the client has connected, published it, and LiveKit has offered it to each subscriber. That takes 1 to 3 s after a phone answers: production showed 0.8 to 2.7 s between an iPhone's connection coming up and its first packet. Whatever the carbon says meanwhile, typically their first words, never arrives as RTP. Clients therefore start the microphone when they connect and stream what it hears to `MediaGrant.preroll_to` (the recorder). This uses LiveKit's pre-connect audio format: a byte stream on `lk.agent.pre-connect-audio-buffer` with `sampleRate` and `channels` attributes, carrying 16-bit little-endian PCM at 24 kHz.
  - The client opens the stream before publishing, keeps streaming until its track is first subscribed plus 0.6 s, and stops 4 s after publishing in any case (LiveKit does not tell a publisher about the hidden recorder).
  - The recorder files each pre-roll for every session of the call (`preroll::Prerolls`). An unnamed one belongs to its sender's next new track; one naming a `trackId`, as LiveKit's own SDKs send it, belongs to that track. Only carbons' PCM is accepted, at most 15 s of it.
  - A session holds a new track back from its mix while the track's pre-roll is arriving, or while the track carries LiveKit's pre-connect flag. The hold lasts at most 4 s for the recorder and 2 s for a representative. The session matches the start of the live audio inside the pre-roll by cross-correlation: 300 ms windows at 4 kHz, at least 0.5 correlation and clearly better than any other lag, confirmed by a second window. This usually succeeds about 0.45 s after the track arrives. If nothing matches (silence), the session places the pre-roll by its timing.
  - The recorder mixes the part of the pre-roll that came before the live audio into the WAV where it belongs, and starts that carbon's Deepgram stream with it. A representative sends it to GPT-Live in one burst, followed by the live audio it held back.
  - Each placement logs `pre-roll placed`, with `prefix_ms`, `held_ms` and `correlation`, which is absent when the pre-roll was placed by timing.
- **Mixing.** libwebrtc decodes every subscribed track (Opus, with its adaptive jitter buffer and loss concealment) and delivers 10 ms frames on one playout clock, resampled to the session's rate. Each session keeps a small buffer per track (40 ms for a representative, 200 ms for the recorder and voicemail) and mixes on a 20 ms tick that follows the audio, not the wall clock.
  - When frames arrive late, on a busy host, the mix waits for them, up to 300 ms for a representative and 3 s for the recorder and voicemail. It then catches up, so a stall delays words instead of cutting holes into them. Only audio later than that is mixed as silence.
  - Latency left over after such a gap is shed by skipping quiet 10 ms blocks, never speech, while a track holds more than 100 ms (representative) or 1.2 s (recorder) of audio.
- **Voicemail player.** It joins as `ring:voicemail`, plays the greeting and a beep (Natural Voice, synthesised by Live readback and cached by voice and text; `greeting.prepare` fills the cache ahead of need, `greeting.forget` drops a deleted account's greetings, and a greeting nobody used for 30 days is deleted), records the caller's track at 48 kHz (at most 120 s), uploads the result to S3, and transcribes it with Deepgram's prerecorded API.
- **Silicon voicemail.** It synthesises the silicon's text in the silicon's voice and uploads it.

### Stored audio
Everything kept is compressed first, and stored once for everyone on the call. A recording costs about 1/50 of the space of the WAV it replaces, and about 1/600 of the storage price once it is in the archive.
- **Format.** Opus in MP4 (`.m4a`), 48 kHz mono, full band: 24 kbit/s while someone speaks and 10 kbit/s while nobody does (`compress.rs`), 7 to 11 MB an hour. Deepgram transcribed it as well as the WAV (6 of 480 words wrong in both). DTX is off: some decoders burst after its pauses.
- **Tiers.** `calls/<ringid>.m4a` is in S3 Standard until the first midnight UTC at least 24 hours after the upload, then in S3 Glacier Deep Archive for good (the bucket's `archive-recordings` rule, `deploy/stack.yaml`). Nothing expires; a recording is deleted only with its call. S3 leaves files under 128 KB (a minute or two) in Standard, because archiving them costs more than it saves. Voicemail (`voicemail/<id>.m4a`) is small and heard later, so it is never archived.
- **Getting one back** (`recordings.rs`). `POST /v1/calls/{ringid}/recording/restore` starts one S3 restore (Standard tier, up to 12 hours) however many people ask. ring-server checks on it every 10 minutes, tells everyone who asked, and the restored copy lasts 7 days. It costs about $0.0004 for an hour's call.
- **Apps that can't play Opus in MP4** get a WAV: ring-media makes `playback/<id>.wav` when one asks, and the `expire-playback-copies` rule removes it after a day. Apps say they can with `X-Ring-Supports: opus_audio`.
- **Recordings from before this** are WAVs under `recordings/`. ring-server has ring-media compress them one at a time while no call is live. ring-media decodes the result and compares its length before the call points to it, and the WAV is deleted 7 days later (`pending_files`).

### livekit-server
A single binary pinned to v1.13.10, run by systemd with no Redis. Its configuration is in `deploy/livekit.yaml`.
- Signalling is on loopback `:7880` behind Caddy at `/rtc`.
- Audio is Opus, and publishers may add RED (redundant audio). For a publisher that sends plain Opus, LiveKit adds RED towards subscribers that accept it (`active_red_encoding`). ring-media's participants receive plain Opus over loopback.
- Media uses 7881/tcp, 7882–7892/udp and 3478/udp (TURN).
- Rooms are named by `ringid`.

### Clients
| Client | Stack | Media | Wake / ringing |
|---|---|---|---|
| iOS + iPadOS | SwiftUI (`apple/`, same project as macOS) | LiveKit Swift 2.17.0 | PushKit VoIP → CallKit; WebSocket while foreground |
| macOS | SwiftUI + AppKit | LiveKit Swift | Login item + MenuBarExtra with a persistent WebSocket; ringing panel and time-sensitive notification; APNs alert as a fallback when the app is not running |
| Android | Kotlin + Jetpack Compose (`android/`) | LiveKit Android 2.29.0 | FCM high-priority data → core-telecom + CallStyle full-screen notification |
| Windows | WinUI 3, C# (`windows/`) | `ring-ffi.dll` (Rust, LiveKit `PlatformAudio`: WASAPI + AEC3) | Tray process at login with a persistent WebSocket; IncomingCall toast plus a ringing window |
| Linux | GTK4/libadwaita, Rust (`linux/`) | `ring-core` media (LiveKit `PlatformAudio`: Pulse/ALSA + AEC3) | Autostart background process with a persistent WebSocket; portal `call.incoming` notification plus a ringing window |
| Web | Next.js 16 on Vercel + Silicon UI (`web/`) | `livekit-client` 2.22.4 | WebSocket while open; Web Push (VAPID) service worker when closed |
| CLI (silicons) | Rust (`crates/ring-cli`) | none (the representative speaks on the server) | Ting (`ring.callIncoming`) to the silicon's local webhook |

Every client publishes one mono microphone track to the same spec: platform echo cancellation, noise suppression and gain control on, capture at 48 kHz where the platform allows it (Bluetooth HFP runs at 16 kHz), and Opus at up to 32 kbps with DTX off (so quiet word onsets are never dropped) and RED on (redundant frames against uplink loss).

When the media grant names `preroll_to`, the Apple, Android and web clients start that microphone track as they connect, not after, and stream its pre-roll (see ring-media) before and while publishing it:
- **Apple:** a `LocalAudioTrackRecorder` on the track; on iOS only once CallKit has activated the audio session.
- **Android:** a sink on the prewarmed default track, halved from 48 kHz.
- **Web:** an AudioWorklet in a 24 kHz `AudioContext`.

A device that starts muted sends none, and muting stops it. The desktop apps (`ring-core`) do not send a pre-roll yet.

Shared Rust crates:
- **`ring-proto`:** wire types.
- **`ring-core`:** client SDK, with the HTTP API, the realtime WebSocket, and LiveKit call media behind the `media` feature. Used by the CLI (API only), the Linux app and `ring-ffi`.
- **`ring-ffi`:** a C ABI over the `ring-core` media, used by Windows.

## Call lifecycle

1. **Create.** `POST /v1/calls`:
   - Resolves the callee through Accounts.
   - Creates the call (`ringing`) and an invitation (60 s), and creates the LiveKit room.
   - A carbon caller gets a media grant immediately and joins the room. Its own client plays the ringback.
   - A silicon caller's representative starts right away, so GPT-Live is connected by the time the callee answers. ring-media holds the start text until someone else's audio is in the room. If the call ends or goes to voicemail unanswered, the representative is stopped. A busy callee gets no pre-started representative.
   - When a carbon calls a callee with voicemail enabled, the server asks ring-media to prepare the callee's three greetings (`greeting.prepare`), so a caller who reaches voicemail never waits for synthesis. Each voice and text is sent once per server run, and a change of voice or greeting prepares the new ones right away.
   - If the callee is a silicon already in a reserved or active call, the invitation is `busy` straight away (see step 5).
   - If the callee blocked the caller (`blocks`), the invitation is stored `hidden`: it skips step 2 entirely, is never busy, and on timeout the call ends `missed` without voicemail. The callee's call lists, `can_view` and event audience leave it out. Everyone else sees it as an ordinary invitation: `call.updated` and `call.ended` share one rendering, and only the creator (for its `direction`) and each member with a hidden invitation get their own. The caller sees an ordinary unanswered invitation. `invite` does the same for an invitee who blocked the inviter.
   - If the callee's Ring account is deleted or still being deleted (a `pending_deletions` row, or `ring_deleted_at` with no settings row since), the invitation is ordinary but skips step 2, is never busy, and on timeout ends with no missed notice and no voicemail. This is checked in the same transaction, and again when the call would go to voicemail. `invite` does the same.
2. **Ring.** For each of the callee's devices with ringing enabled:
   - Sends a WebSocket event `call.incoming`, plus push: APNs VoIP for iOS/iPadOS, FCM for Android, APNs alert for macOS when offline, and Web Push.
   - The devices (and push kinds) the incoming push went to are recorded (`invitation_pushes`, kept a day) in a transaction that checks the invitation is still ringing and not `hidden` (a block can land after the invitation was loaded to ring), and nothing is sent otherwise; cancel pushes go only to them.
   - For a silicon callee, sends a Ting `ring.callIncoming`.
3. **Accept.** `POST /calls/{ringid}/accept`:
   - Atomically claims the invitation (and the device, for a carbon).
   - The call becomes `active`.
   - Ringing stops everywhere else: `call.ringing_stopped`, cancel pushes, and the CallKit/Telecom call ends with "answered elsewhere".
   - A carbon device gets a media grant and joins. From here on (and for a rejoin during an active call), the grant names the recorder as `preroll_to` and allows the device to send data, for its pre-roll. A ringing caller's grant does neither.
   - For each silicon participant whose representative is not already running, ring-media starts one, which speaks the start text first. A silicon caller's pre-started representative is told who answered (`roster.changed`) and then speaks its start text.
   - The recorder and STT start.
4. **During the call.**
   - Transcript entries stream to participants over the WebSocket, and to silicons through Ting in 10 s batches.
   - Delegations go to the owning silicon immediately, with the last 30 s of transcript.
   - `invite` creates more invitations that ring just like step 2.
5. **Busy, declined or missed on a direct call.** The callee is busy, declines, or the 60 s timeout passes, and voicemail is enabled:
   - The call becomes `voicemail`.
   - **Carbon caller:** ring-media plays the callee's greeting and a beep, then records the caller until they hang up (at most 120 s).
   - **Silicon caller:** gets Ting `ring.voicemailOffered` and may `POST /calls/{ringid}/voicemail {text}`.
   - The voicemail is stored, transcribed and delivered: WebSocket and alert push for carbons, Ting for silicons.
   - The call then ends.
6. **Leave or end.**
   - `leave` removes the participant from the call.
   - The call continues while 2 or more participants remain, or 1 remains with a ringing invitation. Otherwise it ends: the room is deleted, the recording is finalised and uploaded, and `call.ended` is sent.
   - A carbon whose media disconnects gets a 30 s grace period to rejoin through `POST /calls/{ringid}/media` before it is treated as having left.
   - That starts with LiveKit's word that they left, which never comes when LiveKit itself dies. So every five minutes, and after its start, ring-server compares the running calls with their rooms. The recorder, which is in the room, also reports a carbon that no device of theirs has brought back for 3 minutes (`carbon.absent`), and ring-server takes them off the call without asking LiveKit.
   - A silicon is on a call only through its representative, which is never restarted once it stops on its own. When it fails, or ends without having been stopped by ring-server, the silicon leaves the call. Nobody is left alone with a voice that has gone: with one person left and nobody ringing, the call ends.
   - A representative's `end_call` (above) is a `leave` for its silicon.
   - **Silicons among themselves** get 30 minutes (`limit_silicons`), and 5 when nothing is said or done, because their voices cost money for as long as they are on a call, also while they are silent. When a carbon was on the call and the last one leaves, LiveKit closes the room after a minute.
7. **Video.** Only carbons have a camera. Device grants allow one microphone and one camera. A device publishes and mutes its camera in the room by itself. LiveKit's `track_published` webhook tells ring-server about the first camera, which marks the call `video`. The recorder and voicemail unsubscribe from cameras as soon as they are published, so video is never recorded or transcribed. A representative keeps only the cameras of devices whose app tells its user that silicons see them: the app sends `X-Ring-Supports: silicon_video`, ring-server puts the attribute `silicon_video` in that device's LiveKit token and says so in the grant, and a device can't change its own attributes. ring-media reports in its `hello` whether its model can see; that is the `silicon_video` feature in `/v1/meta`.
8. **Handoff (carbon only).** Ring's own apps and Silicon Interfaces are all devices, so a call moves between any two of them. Device B calls `POST /calls/{ringid}/media`:
   - The server reads from LiveKit whether A was muted and had its camera on, and tells B, which starts the same way.
   - B becomes the authoritative device.
   - A receives `call.handoff` and leaves, and the server removes A's LiveKit participant after 2 s.
   - The representatives and STT switch to B's track.
   - Nothing is written to the transcript.
   - `POST /calls/{ringid}/handoff` is the other direction: it asks B to take the call (event, and push when B is away) for 60 s. The offer lives in memory; only B's `POST …/media` moves the call.

## Speed, load and cost

Measured on production in December 2026 (one t4g.small in us-west-1, 1.2.0) and on test speech. They explain choices that look arbitrary otherwise.

- **Where the time goes.** Distance. A TCP round trip to us-west-1 took about 235 ms from India and one to Mumbai 54 ms; for two people talking, nothing Ring adds comes near that. The next large gain in how live a call feels is a media server (LiveKit and ring-media) near the people on it, not faster code.
- **Load.** One call of a carbon and a silicon used about 8% of the host's CPU and 1.5 Mbit/s out, over half of it PCM to Deepgram. CPU is what limits the calls on a host, and it is spread over waking up for every packet, with no single thing to speed up. A larger instance is the way to more calls at once.
- **Transcription** is the largest cost of a call between carbons: Deepgram charges for the audio it processes. Two people taking turns for 40 s, sent both ways to Deepgram:

| | 1.2.0 | Opus and only speech |
|---|---|---|
| Audio sent, per person | all 45 s | 13 to 14 s |
| Sent to Deepgram, per call | 1,572 kbit/s | 39 kbit/s |
| ring-media's CPU, per call (on an Apple silicon Mac) | 3.3% | 3.4% |
| Words transcribed, three calls | 168 | 168 |
- **Peer to peer was considered and not built.** The recording, the transcript and every silicon need each person's audio on the server, so a direct path between two devices would be an extra stream, not one saved. It would also show people each other's IP addresses, and it stops working at three. LiveKit forwards without decoding, so relaying costs little.
- **Recording on each device was considered and not built.** Combining local recordings repairs what the network lost, and that was 0 to 0.1% of packets on nearly every call: RED and Opus's concealment already cover it. It would cost every client an upload after the call, clock alignment, and a recording that is wrong when a device never comes back. The one part of a call the network does lose, the first words, is what the pre-roll covers.

## Identity and security
- Every record is keyed by the Silicon Accounts **uuid**. `c:`/`si:` ids are for display and lookup only, because they can change. The Accounts webhook keeps ids, names and photos current.
- Ring sessions are opaque tokens (`rst_…`, stored only as SHA-256 hashes). Each session is one device.
  - The Accounts refresh token is stored encrypted with AES-256-GCM (`RING_ENCRYPTION_KEY`). It is introspected without rotation when a WebSocket connects and every 10 minutes, and once an hour without one.
  - It is refreshed (under a per-session lock) only when an access token is needed to mint a Ting registration proof.
- The web app uses an HttpOnly `ring_session` cookie that belongs to `backend.ring.teamofsilicons.com` alone. The server accepts it only from pages on `ring.teamofsilicons.com` (exact CORS origin, checked on the WebSocket too), and mutations require the `X-Ring-Client` header (CSRF).
- Sessions are tied to the Accounts server that issued them; see [accounts.md](accounts.md#addresses).
- **Account deletion** (`DELETE /v1/me`, or Accounts' `account.deleted`) is first recorded in `pending_deletions` (for the webhook, in the same transaction that marks the event handled). It then runs under a per-account lock: the account leaves its live calls, its sessions are revoked, then one transaction deletes its own data and every call of its that nobody else still has (someone else has a call if they can see it, which the target of a `hidden` invitation cannot, have Ring settings, and have not deleted their own Ring account since), records the S3 keys of their audio in `pending_files`, and removes the `pending_deletions` row. A worker retries pending deletions and S3 deletes at startup and every minute (backoff 1, 2, 4 … minutes, at most an hour). While a deletion is pending, the transactions that create a session, a call, an acceptance or an invitation for that account refuse, so the deletion's scan of live calls cannot miss one. So does a settings change, during the deletion or after it, because a settings row is what marks the account as using Ring again. A request that only changes the account's other rows (a device's push tokens, for example) and was already in flight when its session was revoked can still commit after the deletion. A recording or voicemail that finishes uploading for a call or voicemail that is already gone is queued for deletion when ring-media reports it, and so is the audio of a deleted voicemail. The account's row stays as a tombstone (`on_ring = 0`, `ring_deleted_at`) with its revoked, unnamed sessions, so a repeated request is recognised and calls created before `ring_deleted_at` are never shown to it again, even after it signs in anew; the other people on a kept call still see its name and photo.
- The LiveKit API secret, Accounts app secret, Ting proofs, APNs/FCM keys and the OpenAI/Deepgram keys exist only on the server.
- Ring collects and sends no telemetry. Logs are local (`RUST_LOG`) and never contain tokens or conversation text.

## Deployment
- CloudFormation stack `silicon-ring` (us-west-1): EC2 t4g.small (arm64, AL2023), Elastic IP `13.57.4.48`, S3 bucket `silicon-ring-assets-smdjuu0paizr`, Secrets Manager `silicon-ring/production`, SSM-only administration with no SSH.
- systemd units: `caddy`, `livekit`, `ring-server`, `ring-media`.
- Releases are tarballs in S3 (`releases/<version>-<sha>.tar.gz`). `deploy/deploy.py` installs them over SSM, with a health check and rollback.
- DNS (Namecheap): `backend.ring.` points to the Elastic IP, `ring.` to Vercel, which builds the web app from `web/`.
- Each part keeps its addresses in one file and reads them at run time; see Addresses in the [README](../README.md#addresses).
