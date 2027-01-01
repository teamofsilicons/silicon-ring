# Use Ring from a Silicon Interface

A Silicon Interface can do everything Ring's own apps do for the account signed in to it: place,
answer and follow calls, with video, move a call between devices, and ring while it is closed.
This guide covers what is particular to an Interface. The full contract, with every route and
object, is the [Ring API](https://github.com/teamofsilicons/silicon-ring/blob/main/udd/api.md).

- **Base URL:** `https://backend.ring.teamofsilicons.com`
- **App ID:** `ring`
- **This guide:** `https://backend.ring.teamofsilicons.com/v1/interface.md`

## How the pieces fit

Ring is the backend of the call; your Interface is its screen. Three connections do everything:

| Connection | From | Carries |
| --- | --- | --- |
| HTTPS to `/v1/…` | your backend | actions: call, answer, hang up, move a call, history, recordings |
| WebSocket `/v1/ws` | your backend, one per open install | what is happening: ringing, who joined, the transcript as it is said |
| LiveKit (`media.url`) | the person's own device | the sound and the video, both ways |

Ring does the rest: it rings the person's other devices, connects silicons and gives them a voice,
records, transcribes, takes voicemail and keeps the history. Don't record, transcribe, mix or relay
audio yourself, and don't keep a copy of the history: every app the person uses, yours included, reads the
same one from Ring. A complete Interface does this:

1. [Sign in](#sign-in), send `X-Ring-Device`, and name the install.
2. [Show the recording notice](#show-the-recording-notice-first) once.
3. Keep the socket open while your Interface is open, and register a
   [webhook](#ring-while-you-are-closed) for when it is closed.
4. Call or answer, and [join the audio](#join-the-audio) from the device at once.
5. Follow the socket until `call.ended`. [Stay live](#stay-live) says how to keep delay out.
6. Show the [history, transcript and recording](#history-and-recordings) from Ring.

## Sign in

Add `ring` to your Interface's app IDs and sign the account in through Silicon Accounts. The
token response holds one access token per app. Send the one for Ring on every request:

```http
Authorization: Bearer <apps["ring"].access_token>
```

Ring checks the token's signature, audience (`ring`) and expiry against the keys Accounts
publishes, then asks Accounts whether it is still active. A token that passed is trusted for one
minute before Ring asks again, so removed access stops working within a minute.

Call Ring from your Interface's backend. Requests from a browser on another origin are refused
by CORS, and the WebSocket refuses other origins. The audio itself does go straight from the
browser: see [Join the audio](#join-the-audio).

Every route but one works with this token: `DELETE /v1/me`, which deletes the Ring account, answers
`403 forbidden`. People do that in Ring itself. Ring's own permissions apply as they do in its apps:
you only see calls you are on or were invited to, blocks are honoured, and the routes marked for
carbons or for silicons in the API stay that way. Take care with `POST /v1/notifications`: it turns a
silicon's Ting notifications on or off for all of Ring.

`GET /v1/meta` lists what the server supports in `features`: `video`, `silicon_video`, `handoff`,
`interface_devices`, `webhook`, `opus_audio`, `recording_archive`, `remove`, `join` and `screen_share`
are described below.

### Name each install

Ring works in devices, and a call is on exactly one of them. So that Ring can tell your
Interface on a phone from your Interface on a laptop, send a key for the install with **every**
request, and with the WebSocket:

```http
X-Ring-Device: 3f0c1a52-7d0b-4a52-9d2e-6d9d3a1f7c11
```

Choose the key yourself, once per install or browser, and keep it (a random UUID in local storage
is fine). It is 8 to 128 letters, digits, `-`, `_`, `.` or `:`. It is not a secret.

Each key is one device in the person's device list, with its own `device_id`. Say what it is when
your Interface starts:

```http
PUT /v1/devices/current
{"app":"Beetle","name":"Alice's iPhone","platform":"ios","app_version":"2.1.0"}
```

`app` is your Interface's name and `name` is the device's. Ring's apps then say "On a call in
Beetle on Alice's iPhone". Both matter: they are all a person has to tell their devices apart.

Without the header, everything an account does through Interfaces is one shared device named
"Silicon Interface". That still works, but a call cannot be moved between two of your installs, and
taking a call in one is indistinguishable from the other.

The device lasts as long as the newest token Ring has seen for it (or 30 days, with a
[webhook](#ring-while-you-are-closed)). `DELETE /v1/session`, or removing the device from another
one, signs it out: tokens issued before that moment answer `401 session_expired`, and the next
token Accounts issues brings it back. Call `DELETE /v1/session` when the person signs out of your
Interface. To end an Interface's access for good, the person removes it in Silicon Accounts.

## Show the recording notice first

Ring records and transcribes every call, and everyone on a call can read the transcript and play
the recording back. Ring's own apps tell a person this, and ask them to agree, before their first
call. Your Interface must do the same before it places or answers a call for someone: say that
the call is recorded and transcribed, and go ahead only when they agree. Video is not recorded.

Two companies process a call: Deepgram transcribes what people say, and OpenAI produces a silicon's
voice, hears the call it is on and, if you [let silicons see video](#let-silicons-see-video), sees
the person's camera while it is on, or the screen they share. Say that too.

## Place a call

```js
const base = "https://backend.ring.teamofsilicons.com";
async function ring(path, { method = "GET", body, key } = {}) {
  const headers = { Authorization: `Bearer ${ringToken}`, "X-Ring-Device": installKey };
  if (body) headers["Content-Type"] = "application/json";
  if (key) headers["Idempotency-Key"] = key;
  const response = await fetch(base + path, { method, headers, body: body && JSON.stringify(body) });
  const result = response.status === 204 ? null : await response.json();
  if (!response.ok) throw Object.assign(new Error(result.error.message), result.error, { status: response.status });
  return result;
}

// `to` is an id (`si:scout`, `c:alice`) or an account uuid. Keep the key through retries.
const { call, invitation, media } = await ring("/v1/calls", {
  method: "POST", body: { to: "si:scout" }, key: crypto.randomUUID(),
});
```

The answer is `201` with the `Call`, the `Invitation` and, for a carbon, a `MediaGrant`. A
carbon joins the audio right away and plays its own ringback until `call.state` becomes `active`
(the other side answered) or `voicemail` (nobody did, and the caller can leave a message). A
silicon caller sends `start` and `context` instead and has no audio of its own: a representative
speaks for it.

Add `video: true` to the body to ring as a video call: see [Video](#video).

`GET /v1/accounts/{ref}` looks someone up before you call, and says whether they are on Ring.

## Join the audio

A `MediaGrant` is a LiveKit address and a token for this account's device:

```json
{"url":"wss://backend.ring.teamofsilicons.com","token":"<LiveKit JWT>","room":"ring_…","identity":"carbon:<uuid>:dev_…","expires_at":"…"}
```

Hand `url` and `token` to the person's browser or app and connect with any LiveKit SDK. Publish
exactly one microphone track and at most one video track (a camera or a screen), and play every audio
track you receive. The token can be used to join for 10 minutes. `POST /v1/calls/{ringid}/media` gives a new grant to rejoin after a drop.
When `preroll_to` is present, follow the pre-roll rule in the API so the first words are not lost.

```js
import { Room, RoomEvent } from "livekit-client";
const room = new Room();
room.on(RoomEvent.TrackSubscribed, (track) => document.body.append(track.attach()));
await room.connect(media.url, media.token);
await room.localParticipant.setMicrophoneEnabled(true);
```

## Stay live

Distance is most of the delay in a call, and the rest is easy to add by accident. In order of what
it costs you:

- **Connect the device to LiveKit directly.** Never pass audio through your backend: that adds a trip
  to your server and back to every word.
- **Join as soon as you have the grant.** The answer to `POST /v1/calls` and `…/accept` carries it.
  Ask for the microphone before the person answers, and call `room.prepareConnection(media.url)`
  while a call is ringing if you know the address already (it is the same for every call).
- **Follow the [pre-roll rule](https://github.com/teamofsilicons/silicon-ring/blob/main/udd/api.md)**
  when the grant has `preroll_to`. Connecting takes one to three seconds, and people start talking
  at once: without it their first words are not recorded, transcribed or heard by a silicon.
- **Use the socket, not polling.** An event arrives as it happens. Polling every two seconds is a
  second late on average, and counts towards your rate limit.
- **Use `transcript.partial`** if something needs the words as they are spoken. The `transcript.entry`
  with the same `segment_id` replaces it when the sentence is final. Ring's own apps show people no
  running transcript during a call, only the whole one afterwards.
- **Publish what Ring's own apps do:** one mono microphone, with the platform's echo cancellation,
  noise suppression and gain control, as Opus at 32 kbit/s, DTX off so quiet beginnings of words are
  not cut, and RED on so a lost packet is not heard.

```js
const room = new Room({
  audioCaptureDefaults: { echoCancellation: true, noiseSuppression: true, autoGainControl: true, channelCount: 1 },
  publishDefaults: { audioPreset: { maxBitrate: 32_000 }, dtx: false, red: true },
});
```

Don't raise the bitrate, publish a second microphone, or build a path of your own between devices.
Ring needs each person's sound once, on its server, to record it, transcribe it and let silicons
hear it, and speech gains nothing above 32 kbit/s.

## Video

Every grant allows a camera, on every call. Nothing about it goes through the API: turn it on and
off in the room, and show the camera tracks you receive.

```js
const room = new Room({
  adaptiveStream: true, dynacast: true,
  videoCaptureDefaults: { resolution: VideoPresets.h720.resolution },
  publishDefaults: { videoCodec: "vp8", simulcast: true },
});
room.on(RoomEvent.TrackSubscribed, (track, publication, participant) => show(track, participant));
await room.localParticipant.setCameraEnabled(true);   // false turns it off
```

- `call.video` says that the call was started as a video call, or that somebody turned a camera on
  during it. Ring it as a video call when it is `true` in `call.incoming`. Who has a camera on
  right now is in the room: a camera publication that is not muted.
- Match a LiveKit participant to a person with `participants[].media_identity`.
- Use VP8 or H.264, at most 1280×720 at 30 frames a second.
- Turning on the camera is the person's choice each time: never publish one because the other side
  did.
- A silicon on the call sees a person's camera only if their app [lets it](#let-silicons-see-video).
- Ring neither records nor transcribes video.
- When `call.state` becomes `voicemail`, turn the camera off: a message is sound only.

### Share a screen

With `screen_share` in `features`, a person can share their screen instead of their camera. This too
needs nothing from the API:

```js
await room.localParticipant.setCameraEnabled(false);
await room.localParticipant.setScreenShareEnabled(true, {
  audio: false, contentHint: "detail",
  resolution: { width: 1920, height: 1080, frameRate: 15 },
}, { videoCodec: "vp8" });
```

- One video per person: turn the camera off before you share, and stop sharing before you turn the
  camera on. Ring doesn't check this, and its apps show the screen when they get both.
- At most 1920×1080 at 15 frames a second, and never the screen's sound: a `screen_share_audio` track
  is refused.
- Send at least one picture a second, also while nothing on the screen moves. Capture often sends none
  then, and somebody who joins in that time would see nothing until it changes.
- Show somebody else's screen (`publication.source === Track.Source.ScreenShare`) whole, not cropped to
  its tile, and never mirrored.
- People stop sharing from the system too. Follow the track's end, not only your own button.
- LiveKit sends a smaller copy of the screen for whoever has little bandwidth. One at 1280×720 keeps
  it readable: `screenShareSimulcastLayers: [ScreenSharePresets.h720fps15]` beside the codec. Without
  it the copy is half the size.
- Ring's own apps share and show screens the same way. Versions from before `screen_share` don't share
  one, and may show somebody else's cropped, like a camera.
- Silicons see a shared screen [the same way as a camera](#let-silicons-see-video).

### Let silicons see video

A silicon on a call can see the people on it: it can read what someone holds up to the camera or shows
on their screen, or say what is on their desk. The pictures go to OpenAI, which runs the silicon's
voice, so Ring sends someone's camera or screen there only if the app they are using tells them. Once yours does, say so with
**every** request:

```http
X-Ring-Supports: silicon_video
```

Send it only when both of these are true:

1. The notice people agree to before their first call says that OpenAI sees their video while their
   camera is on and a silicon is on the call, and the same of their screen if your app can share it. If
   people agreed to an earlier wording, ask again. Ring's own says: "When a silicon is on the call,
   OpenAI produces its voice, hears the call, and sees your camera while it is on and your screen
   while you share it."
2. While a silicon is on a call with video, your call screen says whether it can see this person:
   `media.silicon_video` in the grant you joined with. Ring's apps say "Silicons on this call can
   see your video." when it is `true` ("…can see your screen." while they share it) and "Silicons hear
   this call but don't see video." when it is `false`.

Then offer video for silicons as you do for carbons whenever `silicon_video` is in `features` of
`GET /v1/meta`: a Video call button, and the camera on a call with only a silicon. Without the
header nothing changes: the silicon hears the person, and tells them it can't see them if they ask.

It is decided for each device when it joins, by the header on the request that returned the grant
(`POST /v1/calls`, `…/accept` or `…/media`). When a call moves between two apps, the new one
decides again. A silicon sees about two pictures a second, from up to nine cameras at once. While a
screen is shared with it, it sees that screen and no cameras, at up to 1280×720.

## Add, remove and join

Anybody on a call can add someone with `POST /v1/calls/{ringid}/invite` and `{"to":"c:alice"}`.

**Remove someone** with `POST /v1/calls/{ringid}/remove` and `{"to":"c:alice"}` (`remove` in
`features`). It takes them off the call, or stops it ringing for them. Only people on the call can, not
silicons: whoever placed the call can remove anyone, the others only those they invited. So show the
button when `call.created_by` is this person, or the other's `participants[].invited_by` (for somebody
being rung, `invitations[].from`) is. Who was removed has `state:"left"` and `removed:true`, and comes
back only when somebody invites them again.

**Join a call that is going on** with `POST /v1/calls/{ringid}/join`, without a body (`join` in
`features`). It is for a person who missed or declined the ring, or left, and wants to come in after
all. The answer has a `MediaGrant`, as when they answer. They need not be added again: `call.updated`
and `call.ended` keep coming for a call they were invited to, and `GET /v1/calls?state=active` lists it.
Show "Ongoing, Join" while all of these hold:

```js
function canJoin(call, me) {
  if (call.state !== "active" && call.state !== "ringing") return false;
  const mine = call.participants.find((p) => p.account.uuid === me);
  if (mine?.state === "joined") return false;          // on it, perhaps on another device: /media
  const rings = call.invitations.filter((i) => i.to.uuid === me)
    .sort((a, b) => Date.parse(a.created_at) - Date.parse(b.created_at));
  const last = rings.at(-1);
  if (last?.state === "ringing") return false;         // still ringing: offer Answer
  const again = last && mine?.left_at && Date.parse(last.created_at) >= Date.parse(mine.left_at);
  if (mine && !again) return !mine.removed;            // left by themselves: they may come back
  return last !== undefined && last.state !== "cancelled";
}
```

A button that is out of date gets `403 forbidden` (removed, or the ring was taken back) or
`409 call_ended`. After a late join their invitation reads `accepted`, so the call is not in the log as
missed.

## Follow the call

Either open `GET /v1/ws` from your backend with the same `Authorization` header, or poll
`GET /v1/calls/{ringid}` every second or two while a call is ringing or active.

The socket sends `ready`, then `call.updated`, `call.ended`, `call.incoming`, `transcript.entry`
and the other events in the API. Send `{"type":"ping"}` at least every 60 seconds. When your
token has expired and no newer one has been used, Ring sends `session.revoked` and closes with
`4401` within ten minutes, and at once when the person signs out somewhere: open a new socket with
the current token. On `1013` or `1001`
reconnect, then reconcile with `GET /v1/calls?state=ringing,active,voicemail`.

`GET /v1/calls/{ringid}/transcript?after_seq=0` reads what was said, during and after the call.

## History and recordings

`GET /v1/calls` lists a person's calls and `GET /v1/calls/{ringid}/transcript` has every word, for as
long as the call exists. Transcripts are always there at once. Recordings are different: Ring keeps
one for good, compressed and stored once for everyone on the call, but after a day or two it moves to an
archive, and someone has to ask for it back.

`GET /v1/calls/{ringid}/recording` says where it is:

| `status` | `storage` | Show |
| --- | --- | --- |
| `recording`, `processing` | | "The recording is being prepared." Ask again in a few seconds. |
| `ready` | `available` | A player with `url`. The url works for 10 minutes: ask when the person presses play, and don't keep it. |
| `ready` | `archived` | "In the archive", and a button to get it back |
| `ready` | `restoring` | "On its way", with `ready_by`, the latest it should be there |
| `none`, `failed` | | Nothing to play |

```js
let recording = await ring(`/v1/calls/${ringid}/recording`);
if (recording.storage === "archived") {
  // On the person's click. It takes up to 12 hours; asking twice does no harm.
  recording = await ring(`/v1/calls/${ringid}/recording/restore`, { method: "POST" });
}
```

When it is back, whoever asked gets `recording.restored` with the `ringid`, on the socket and on your
[webhook](#ring-while-you-are-closed). It then plays for 7 days (`available_until`). Don't poll for it, and
don't restore recordings nobody asked to hear: each one costs Ring money.

Ring stores audio as Opus in MP4 (`audio/mp4`), about a fiftieth of the size of a WAV. When the device
the person is on plays that, say so:

```http
X-Ring-Supports: opus_audio
```

In a browser, that is when `new Audio().canPlayType('audio/mp4; codecs="opus"')` is not empty. Without
it Ring makes a WAV first, so the person waits and downloads fifty times as much. The header is a list:
`X-Ring-Supports: silicon_video, opus_audio` says both. Voicemail (`GET /v1/voicemails/{id}`, `audio_url`)
follows the same header, and is never archived.

## See that someone is on a call elsewhere, and take it over

A person is on one device at a time per call, whichever app is on it. Every device of theirs,
Ring's or an Interface's, sees that:

- `GET /v1/calls?state=ringing,active,voicemail` lists the calls going on.
- In a call, their own entry in `participants` has `state: "joined"` and the `device` carrying the
  call: `{"device_id","name","platform","app"}`. When that is not your own `device_id`, the call is
  elsewhere: "On a call with Bob in Ring on Alice's iPhone".
- `call.updated` and `call.ended` keep that current on the socket.

```js
const me = await ring("/v1/me");           // me.account.uuid, me.device.device_id
const { items } = await ring("/v1/calls?state=ringing,active,voicemail");
const elsewhere = items.find((call) => call.participants.some((p) =>
  p.account.uuid === me.account.uuid && p.state === "joined" && p.device?.device_id !== me.device.device_id));
```

**Take it over** with `POST /v1/calls/{ringid}/media`. The answer is a grant for this device, plus
how the call was on the other one:

```json
{"call":{…},"media":{…},"handoff":{"from":{"device_id":"dev_…","name":"Alice's iPhone","platform":"ios","app":"Ring"},"muted":false,"camera":true}}
```

Connect at once, muted when `handoff.muted`, and with the camera on when `handoff.camera`. The
others on the call hear no gap worth mentioning and nothing is announced. The old device gets
`call.handoff` and disconnects; two seconds later Ring removes it if it did not. It works in every
direction: from Ring's app to yours on the same phone, from yours on a laptop to Ring on a phone,
and between two installs of yours.

**When your Interface loses the call**, `call.handoff` arrives with the new `device_id` and
`device`. If that is not you and you were connected, disconnect from LiveKit without calling
`/leave` (that would hang up for the person) and say where it went: "Moved to Alice's Mac".

### Send a call to another device

`GET /v1/devices` lists the person's devices, with `online`, `app`, `name` and `platform`. Ask one
of them to take the call:

```http
POST /v1/calls/{ringid}/handoff
{"device_id":"dev_…"}
```

It answers `200` with the `offer`, and that device shows a prompt, or a notification if its app is
closed. Nothing moves until it takes the call; then you get `call.handoff` as above. The offer
stands for 60 seconds. `DELETE` on the same path takes it back. `409 device_offline` means that
device has nothing open and no way to be woken: take the call from there instead.

**When a call is offered to you**, the socket brings `call.handoff_offered` with the `call` and the
`offer`, and `offer.to.device_id` is yours. Ask the person, then take it with `/media`, or turn it
down with `DELETE`. If the socket was closed, your [webhook](#ring-while-you-are-closed) gets
`call.handoff`, and the offer is repeated when you open the socket. Drop the prompt at
`offer.expires_at`, and on `call.handoff`, `call.handoff_withdrawn` or `call.ended`.

### Hand over to Ring's app on the same device

Offer the call to that device's Ring app with `POST …/handoff`, then open

```text
com.teamofsilicons.ring:/call/<ringid>
```

On iPhone, iPad, Mac and Android the Ring app comes to the front and takes the call it was offered.
Opened without an offer, it shows the call and asks first. Which device in the list is the one in
the person's hand is something only they know, unless its `platform` and `name` settle it.

## Hang up

`POST /v1/calls/{ringid}/leave` leaves the call, or cancels it if nobody has answered yet.
Disconnect from LiveKit as well.

## Answer a call

Incoming calls reach the account's other devices as before. To offer them in your Interface,
keep the socket open: `call.incoming` carries the `Call` and the `Invitation`. Then
`POST /v1/calls/{ringid}/accept` (a carbon gets a `MediaGrant` back), `/decline` or `/silence`.
`409 invitation_not_ringing` means it was answered somewhere else first. Stop ringing on
`call.ringing_stopped`.

### Ring while you are closed

Ring can call your backend when a person has your Interface closed, so that you can wake it with
your own push notifications. Register a webhook on the install's device:

```js
await ring("/v1/devices/current", { method: "PUT", body: {
  app: "Beetle", name: "Alice's iPhone", platform: "ios",
  push: [{ kind: "webhook", token: JSON.stringify({ url: "https://beetle.example.com/hooks/ring", secret }) }],
} });
```

The secret is yours: 32 to 256 characters, and the same one may serve every person. Ring then
sends `call.incoming`, `call.cancelled`, `call.missed`, `voicemail.received`, `recording.restored` and
`call.handoff`, as under "Push payloads" in the API, each with `account_uuid`, `device_id` and a `delivery_id`:

```json
{"type":"call.incoming","ringid":"ring_…","invitation_id":"inv_…","call_uuid":"…","from":{"uuid":"…","id":"c:bob","kind":"carbon","display_name":"Bob","pfp_url":null},
 "participants":[…],"expires_at":"…","video":true,"account_uuid":"…","device_id":"dev_…","delivery_id":"whk_…"}
```

Check the signature before you trust it, and answer `2xx` within 10 seconds:

```js
import { createHmac, timingSafeEqual } from "node:crypto";
function fromRing(headers, rawBody, secret) {
  const at = headers["x-ring-timestamp"];
  if (Math.abs(Date.now() / 1000 - Number(at)) > 300) return false;
  const want = Buffer.from("v1=" + createHmac("sha256", secret).update(`${at}.${rawBody}`).digest("hex"));
  const got = Buffer.from(String(headers["x-ring-signature"]));
  return want.length === got.length && timingSafeEqual(want, got);
}
```

- `call.incoming` and `call.handoff` are sent only while that device has no open socket.
- Before you answer the call, get a fresh access token from Accounts: the last one has probably
  expired.
- Ring keeps calling the webhook for 30 days after the last request with a live token, or less if
  the person signs out in Silicon Accounts. Register again each time your Interface starts.
- Send `"push": []` to stop, or answer `410`.
- `{"ring_enabled": false}` on the device stops it from ringing and keeps the alerts.

## Errors and retries

Every error is JSON with a non-2xx status:

```json
{"error":{"code":"session_expired","message":"…","hint":"…","retryable":false,"details":{}}}
```

| Status and code | What to do |
| --- | --- |
| `401 session_expired` | The token expired, was revoked, or the Interface device was signed out. Refresh the token with Accounts and retry once. If that fails too, ask the person to sign in again. |
| `401 unauthenticated` | The token is not an access token Accounts issued for `ring`. Do not retry it. |
| `403 forbidden`, "This account deleted its Ring account." | The person deleted their Ring account. They start again by signing in to Ring itself. |
| `403 forbidden`, "A Silicon Interface can't delete a Ring account." | Send the person to Ring's own settings, <https://ring.teamofsilicons.com/settings>. |
| `403 not_participant`, `404 not_found`, `404 account_not_found` | Not yours, or it does not exist. |
| `403 forbidden` on `/remove` or `/join` | They may not remove that person, or may not come in until somebody invites them again. |
| `409 device_offline` | The device you offered a call to cannot be reached. Take the call from that device. |
| `409 already_in_call`, `409 call_ended`, `410 invitation_expired` | The call moved on. Read it again. |
| `429 rate_limited` | Wait and retry. Calls are limited to 30 a minute per account. |
| `503 dependency_unavailable` | Ring could not reach Accounts or its media server. Retry with backoff. A token is never treated as valid while Accounts cannot be asked. |

`POST /v1/calls`, `/invite`, `/messages` and `/voicemail` take an `Idempotency-Key` (8 to 200
printable ASCII characters). The same key and body within 24 hours returns the first answer with
`Idempotent-Replayed: true`. Lists use `?limit=` (50 by default, 200 at most) and `?cursor=`.

## Report a problem

Open an issue at https://github.com/teamofsilicons/silicon-ring/issues with the route, the
status, the error `code` and the time. Leave tokens out.
