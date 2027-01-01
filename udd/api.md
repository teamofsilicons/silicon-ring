# Silicon Ring API (v1)

This document is the contract between `ring-server` and every client. `crates/ring-proto` implements these types in Rust, and every other client mirrors them exactly.

## Basics

- **Base URL:** `https://backend.ring.teamofsilicons.com`, for every client, the web app included. Local development uses `http://127.0.0.1:8765`. The site, `https://ring.teamofsilicons.com`, answers no API calls. Up to version 1.3.0 it does; use the address above, which works for every version.
- **Browsers:** only pages on `web_url` (from `GET /v1/meta`) may call the API with the session cookie.
- **Format:** JSON (UTF-8) for every body.
- **Times:** RFC 3339 UTC with milliseconds, e.g. `2026-10-15T09:30:00.000Z`.
- **Durations:** integer milliseconds (`*_ms`).
- **Authentication:** `Authorization: Bearer rst_<64 hex>` (native apps and the CLI), or the `ring_session` cookie (web). A Silicon Interface sends the access token Accounts issued it for Ring instead: see [Silicon Interfaces](#silicon-interfaces).
  - Cookie-authenticated `POST`, `PATCH`, `PUT` and `DELETE` requests must carry `X-Ring-Client: web`. Otherwise the server returns `403 csrf`.
- **Idempotency:** `POST /v1/calls`, `/invite`, `/messages` and `/voicemail` accept an `Idempotency-Key` header (8–200 printable ASCII).
  - A retry with the same key and the same body, within 24 h, returns the original response with the header `Idempotent-Replayed: true`.
  - The same key with a different body returns `409 idempotency_conflict`.
  - While the first request with a key is still running, a retry gets `409 conflict` with `retryable: true`.
  - Failed responses (non-2xx) are not remembered, so the same key can be retried.
- **Pagination:** `?limit=` (default 50, max 200) and `?cursor=`. Responses are `{"items":[…],"next_cursor":"…"|null}`.

### Errors

Every error has a non-2xx status and this body:

```json
{"error":{"code":"invitation_expired","message":"The invitation expired.","hint":"Start a new call.","retryable":false,"details":{}}}
```

| Status | Codes |
|---|---|
| 400 | `invalid_input`, `text_too_long`, `context_required` |
| 401 | `unauthenticated`, `session_expired` |
| 403 | `forbidden`, `csrf`, `carbon_use_app`, `silicon_use_cli`, `not_participant` |
| 404 | `not_found`, `account_not_found` |
| 409 | `conflict`, `invitation_not_ringing`, `already_in_call`, `context_approval_required`, `idempotency_conflict`, `call_ended` |
| 410 | `invitation_expired` |
| 429 | `rate_limited` |
| 503 | `dependency_unavailable` |

For `text_too_long`, `details` is `{"field","limit","length"}`. Lengths count Unicode code points.

### Text limits

| Field | Limit |
|---|---|
| context, each part and the merged result (joined with `"\n\n"`) | 400 |
| start | 100 |
| thinking/commentary message | 160 |
| decline reason | 200 |
| voicemail text | 600 |
| greeting | 300 |
| device name | 80 |

## Shared objects

### Account
```json
{"uuid":"0080c488-a9e9-4c22-aa91-1c7a639f1d7b","id":"si:tos","kind":"silicon","display_name":"TOS","pfp_url":"https://…"}
```
- `kind` is `"carbon"` or `"silicon"`.
- `display_name` and `pfp_url` may be `null` when the account has never signed in to Ring. Clients then show the `id` and an initials avatar.
- Every request field that names a person (`to`, `with`, `from`) takes an **actor reference**: `c:handle`, `si:handle`, `@c:handle`, or an account uuid.

### Device
Each signed-in session is one device.
```json
{"device_id":"dev_01k8…","name":"Shubham's iPhone","platform":"ios","app_version":"1.0.0","app":"Ring",
 "created_at":"…","last_seen_at":"…","online":true,"ring_enabled":true,"current":true,
 "push":[{"kind":"apns_voip","environment":"production"}]}
```
- `platform` is one of `ios`, `ipados`, `macos`, `android`, `windows`, `linux`, `web`, `cli`.
- A silicon's devices are always `cli`. Only silicons may use `cli`.
- `app` is `"Ring"` on Ring's own apps, and on a Silicon Interface's device the name the Interface gave itself (`null` until it does). Older servers send none.
- `push[].kind` is one of `apns_voip`, `apns`, `fcm`, `webpush`, `webhook` (Interfaces only).
- Push tokens are never returned.

### Call
```json
{
  "ringid":"ring_01k8…",
  "state":"ringing",
  "created_at":"…","answered_at":null,"ended_at":null,
  "end_reason":null,
  "created_by":{Account},
  "direction":"outgoing",
  "participants":[Participant],
  "invitations":[Invitation],
  "recording":{"status":"none","duration_ms":null},
  "voicemail_id":null,
  "video":false
}
```
- `video` is `true` once the call was started as a video call or anyone turned a camera on during it, and stays `true`. A shared screen alone doesn't set it. Who has a camera on or shares a screen right now is in the LiveKit room, like who is muted. Older servers send none.
- `state` is one of `ringing`, `active`, `voicemail`, `ended`.
- `end_reason` is one of `completed`, `cancelled`, `declined`, `missed`, `busy`, `failed`, `server_restart`.
- `direction` is `outgoing` or `incoming`, relative to the viewer.
- `recording.status` is one of `none`, `recording`, `processing`, `ready`, `failed`.

### Participant
Participants are the people who have joined. Callers join at creation; callees join on accept.
```json
{"account":{Account},"state":"joined","joined_at":"…","left_at":null,"invited_by":null,
 "device":{"device_id":"dev_…","name":"Shubham's iPhone","platform":"ios","app":"Ring"},
 "representative":null,
 "media_identity":"carbon:<uuid>:dev_…","removed":false}
```
- `state` is `joined` or `left`.
- `removed` is `true` when they are `left` because [somebody took them off the call](#post-v1callsringidremove-carbons). It is `false` again once they are back on it. Older servers send none.
- `device` is set for carbons: it is the device that carries their audio and video, with the `app` as in [Device](#device). It is `null` until a device connects. Your own participant's `device` is how each of your devices and Interfaces knows that you are on a call, and where.
- `representative` is set for silicons: `{"status":"starting"|"live"|"failed"|"ended","voice":"gleam"}`.
- `media_identity` is the participant's current LiveKit identity, or `null`. Clients use it to match LiveKit speakers to accounts.

### Invitation
```json
{"invitation_id":"inv_01k8…","ringid":"ring_…","from":{Account},"to":{Account},
 "state":"ringing","reason":null,"created_at":"…","expires_at":"…","answered_at":null,"silenced":false,"call_uuid":"6c1b…"}
```
- `state` is one of `ringing`, `accepted`, `declined`, `missed`, `cancelled`, `busy`.
- `reason` is the decline reason, if one was given.
- `call_uuid` is a UUID for CallKit and Telecom. It stays the same in push payloads.

### MediaGrant
```json
{"url":"wss://backend.ring.teamofsilicons.com","token":"<LiveKit JWT>","room":"ring_…","identity":"carbon:<uuid>:dev_…","expires_at":"…","preroll_to":"ring:recorder","silicon_video":true}
```
Connect with any LiveKit SDK using `url` and `token`. Publish exactly one microphone track, and at most one video track: a camera (source `camera`) or a screen (source `screen_share`), never both at once. Subscribe to every audio track, and to the video tracks you show. The token is valid for joining for 10 minutes.

**Video.** Any carbon on any call may turn a camera on or off at any time; it needs nothing from the server. Use VP8 (every client decodes it; H.264 is also accepted) with simulcast, at most 1280×720 at 30 frames a second. Turn the camera off with the SDK's camera switch (a muted or unpublished track both mean off). Ring neither records nor transcribes video. A call in voicemail takes sound only: turn the camera off.

**Sharing a screen.** With `screen_share` in the server's `features`, any carbon on any call may share a screen in place of their camera, also without asking the server.
- Publish it as one video track with source `screen_share`, at most 1920×1080 at 15 frames a second, in the same codecs. Its sound can't be shared: `screen_share_audio` is refused.
- Turn the camera off first, and stop sharing before you turn it on again. The server doesn't enforce this. An app that receives both from one person shows the screen.
- Send at least one picture a second while nothing on the screen moves. Otherwise somebody who joins then sees nothing until it changes.
- Show somebody else's screen whole: not cropped to its tile, and never mirrored.
- Older servers refuse the track, so offer it only where `features` has `screen_share`.

**Silicons and video.** `silicon_video` is `true` when silicons on the call see this device's camera, or the screen it shares. That takes both the server's `silicon_video` feature and an app that tells its user so: the request that returned the grant carried `X-Ring-Supports: silicon_video` (a comma-separated list; other values are ignored). The app has then said, in the notice people agree to before their first call, that OpenAI sees their video (their screen too, if the app can share it) when a silicon is on the call, and its call screen shows `silicon_video` while a silicon is there. Without the header it is `false`, and the silicon only hears that person. It holds for the device's stay in the room: a rejoin or a handoff decides again. While anyone's screen is shown to a silicon, it sees the screen and no cameras, at up to 1280×720.

`preroll_to` is present when the call is already in progress (an answer, or a rejoin). The device should then start its microphone as it connects. Before publishing the track, it opens a LiveKit byte stream to that identity on topic `lk.agent.pre-connect-audio-buffer`, with attributes `sampleRate` and `channels`. It streams the microphone's 16-bit little-endian PCM there, from the moment it answered until its track is first subscribed plus 0.6 s, or at most 4 s after publishing. Ring puts that audio in front of the track in the recording, the transcript and what a silicon's representative hears, so first words are not lost while the call connects. A muted device sends none.

### TranscriptEntry
```json
{"seq":12,"at":"…","offset_ms":5230,"kind":"speech","actor":{Account},"text":"Hello!","data":{}}
```
- `offset_ms` is measured from `answered_at`.
- `actor` and `text` may be `null`.

| `kind` | `data` |
|---|---|
| `call_started` | `{}` |
| `answered` | `{"after_ms":4200}` |
| `joined` | `{}` |
| `left` | `{}`, or `{"removed_by":Account}` when somebody took the `actor` off the call |
| `invited` | `{"invitee":Account}` |
| `declined` | `{"reason":…}` |
| `missed` | `{}` |
| `busy` | `{}` |
| `speech` | `{"segment_id"}` (see below) |
| `delegation` (private) | `{"delegation_id","request"}` |
| `thinking` (private) | `{"delegation_id"}` |
| `commentary` (private) | `{"delegation_id"}` |
| `voicemail` | `{"voicemail_id"}` |
| `call_ended` | `{"reason"}` |
| `note` | — |

The private kinds are visible only to the silicon that owns them.

A `speech` entry's `data.segment_id` is the same id as the `transcript.partial` events it finalises. Clients replace the interim line that has this `segment_id` with the entry. If `segment_id` is absent, they replace the newest interim line of the same speaker.

### Delegation
```json
{"delegation_id":"dlg_…","ringid":"ring_…","silicon":{Account},"created_at":"…","status":"open",
 "request":"Check the weather in Mumbai.","context":[TranscriptEntry],"replies":[{"kind":"thinking","text":"…","at":"…"}]}
```
- `status` is `open` or `closed`.
- `context` holds the transcript entries from the 30 s before the delegation.
- `request` is the representative's request text. It is `null` if GPT-Live provided none.

### Voicemail
```json
{"voicemail_id":"vm_…","ringid":"ring_…","from":{Account},"to":{Account},"reason":"busy",
 "decline_reason":null,"created_at":"…","duration_ms":8200,"audio_status":"ready",
 "transcript":"Hey, call me back.","transcript_status":"ready","read":false}
```
- `reason` is `busy`, `declined` or `missed`.
- `audio_status` is one of `recording`, `processing`, `ready`, `failed`.
- `transcript_status` is one of `pending`, `ready`, `failed`.

### Settings
```json
{"voice":"gleam",
 "representative":{"default_context":"","context_mode":"append","context_required":false},
 "voicemail":{"enabled":true,"greetings":{"busy":null,"declined":null,"missed":null}},
 "revision":3}
```
- `voice` is the silicon's representative voice. For carbons it is the voice that reads their text greetings.
- `representative` applies to silicons only.
- `context_mode` is `append`, `prepend` or `overwrite`.
- A `null` greeting means the built-in default.

## Public endpoints

### `GET /healthz`
Returns `{"status":"ok","app":"ring","version":"1.0.0"}`.

### `GET /v1/meta`
```json
{"app_id":"ring","version":"1.0.0","api_version":"v1",
 "accounts_url":"https://accounts.teamofsilicons.com",
 "web_url":"https://ring.teamofsilicons.com",
 "redirect_uris":{"native":"com.teamofsilicons.ring:/auth/callback","loopback":"http://127.0.0.1/auth/callback"},
 "limits":{"context":400,"start":100,"message":160,"decline_reason":200,"voicemail_text":600,"greeting":300},
 "ringing_seconds":60,"voicemail_max_seconds":120,
 "voices":[{"id":"gleam","name":"Gleam","description":"Bright and friendly"}],"default_voice":"gleam",
 "webpush_public_key":"B…",
 "features":["video","handoff","interface_devices","webhook","silicon_video","opus_audio","recording_archive","remove","join","screen_share"]}
```
`features` names what this server has beyond the first v1. Older servers send none. `opus_audio` and `recording_archive` are described under [the recording](#get-v1callsringidrecording). `silicon_video` is there while the voice model silicons use can see (`RING_GPT_LIVE_MODEL`). `remove` and `join` are the two requests of that name on a call, and `screen_share` says that a [media grant](#mediagrant) lets a device share its screen.

## Authentication

### `POST /v1/auth/silicon`: CLI (silicons only)

Request:
```json
{"slt":"slt_…","label":"ring CLI on host (macOS)"}
```
Response `200 Session`:
```json
{"session_token":"rst_…","expires_at":"…","account":{Account},"device_id":"dev_…"}
```
- The server exchanges the SLT with Accounts and requires `kind == "silicon"`. A carbon is refused with `403 carbon_use_app`, and that Accounts sign-in is revoked.
- An SLT is single-use. After an uncertain failure, mint a new one rather than resending the old one.
- Errors: a reused SLT returns `409 conflict`. If Accounts refuses the SLT, the response is `401 unauthenticated`. If Accounts cannot be reached, it is `503 dependency_unavailable`.
- On success the server also registers the silicon's Ting subscription. This is best effort; check it with `GET /v1/notifications`.

### `POST /v1/auth/carbon`: native apps (carbons only)

Request:
```json
{"code":"sac_…","code_verifier":"…","redirect_uri":"com.teamofsilicons.ring:/auth/callback","label":"Shubham's iPhone"}
```
Response: `200 Session`.

The flow:
1. The app builds the hosted sign-in URL: `{accounts_url}/authorize?response_type=code&app_id=ring&redirect_uri=<uri>&scope=profile&state=<random>&code_challenge=<S256(verifier)>&code_challenge_method=S256`. It opens that URL with `ASWebAuthenticationSession`, Custom Tabs, or the system browser.
2. The app checks `state`.
3. The app posts the code and the verifier here.

Allowed `redirect_uri` values:
- `com.teamofsilicons.ring:/auth/callback` (Apple, Android)
- `http://127.0.0.1:<any port>/auth/callback` (Windows, Linux)

Errors:
- A silicon is refused with `403 silicon_use_cli`, and that Accounts sign-in is revoked.
- A reused code returns `409 conflict`.
- If Accounts refuses the code (expired, wrong verifier or redirect), the response is `401 unauthenticated`.
- If Accounts cannot be reached, it is `503 dependency_unavailable`.

### Web sign-in (carbons)

1. `GET /v1/auth/web/start?next=/` sets the `ring_login` cookie (state plus the server-side PKCE verifier, 10 min) and returns `302` to Accounts.
2. Accounts redirects to `GET /v1/auth/web/callback?code=…&state=…`. The server exchanges the code, sets `ring_session` (`HttpOnly; Secure; SameSite=Lax; Path=/`), and returns `302` to `next`.

Both redirects are `302 Found`. On errors the callback instead redirects (`302`) to `{web_url}/?signin_error=<code>`:

| `signin_error` | Meaning |
|---|---|
| `login_expired` | The `ring_login` cookie is missing, unreadable or older than 10 min. Start again. |
| `state_mismatch` | `state` does not match the cookie. |
| `access_denied` | The person cancelled at Accounts. |
| `signin_failed` | Any other failure, including a reused or refused code. |
| `silicon_use_cli` | A silicon signed in. Silicons use the ring CLI. |
| `dependency_unavailable` | Silicon Accounts could not be reached. |

### Silicon Interfaces

An Interface that lists the app ID `ring` gets `apps["ring"].access_token` from Silicon Accounts when someone signs in to it. It sends that token as `Authorization: Bearer <token>` on any route, with no exchange first. [docs/interface.md](../docs/interface.md) is the guide for Interface creators; the server serves it at `GET /v1/interface.md` (public, `text/markdown`), which is the address Ring's Silicon Apps listing gives.

- A Bearer value shaped like a JWT is treated as an Accounts token; anything else is a Ring session token, as before.
- The server checks the signature (EdDSA, against `GET {accounts_url}/.well-known/jwks.json`), the audience (`ring`) and the expiry. It then introspects the token with Ring's app credentials and requires `active`, `token_type: "access_token"`, `client_id: "ring"` and the same `sub`. A token that passed is remembered by hash for 60 s.
- Errors: `401 unauthenticated` for a token that is not Ring's. `401 session_expired` for one that expired or is no longer active. `503 dependency_unavailable` when Accounts cannot be asked.
- Carbons and silicons are both accepted. Each install of an Interface is one **Interface device**: the request names the install with the header `X-Ring-Device: <key>`, a stable key the Interface chose (8–128 letters, digits, `-`, `_`, `.` or `:`; anything else is `400 invalid_input`). `device_id` is derived from the account uuid and the key, `name` starts as `"Silicon Interface"`, `platform` and `app` as `null`. Without the header, the account has one shared Interface device for everything, as before. The key proves nothing; the token does. An account can have 50 (`409 conflict` beyond that).
- An Interface device has no Ring session token and no stored refresh token. Its expiry is the latest token expiry seen. With a `webhook` push registration it stays listed and reachable for 30 days after the last token, or until that token expires if Accounts reports a sign-out of the account (`membership.signed_out`) in the meantime. After such a report every Interface of the account has to show its token again, because Ring cannot tell which one was signed out: their sockets close with `4401`, and the next request with a token that Accounts still calls live goes on as before.
- `DELETE /v1/session`, or deleting the device from another one, revokes it. Tokens issued (`iat`) at or before that moment get `401 session_expired`; a token issued later restores it.
- The first accepted token puts the account on Ring, as a sign-in does. An account that deleted its Ring account gets `403 forbidden` until it signs in to Ring itself.
- Every route is available with an Accounts token except `DELETE /v1/me`, which answers `403 forbidden`: only Ring itself deletes a Ring account. `POST /v1/notifications` registers Ting with the token sent.
- On `GET /v1/ws`, an Interface device's socket gets `session.revoked` and `4401` once its expiry has passed (checked every 10 min).

### Session endpoints

- `GET /v1/me` → `{"account":{Account},"device":{Device}}`
- `DELETE /v1/session` → `204`. Signs out this device and revokes its Accounts sign-in.

### `DELETE /v1/me`: delete your Ring account

Request `{"confirm":"delete"}`; any other body returns `400 invalid_input`. Response `204`. It works for carbons and silicons with a Ring session, never with an Accounts token (`403 forbidden`), and a web cookie session needs `X-Ring-Client: web` like any other mutation (the response also clears the cookie).

In order, the server:
1. Takes the account off every live call on every device. It leaves the calls it is on; ringing invitations to or from it are cancelled. A direct call still ringing it ends as `declined` with no voicemail, and a voicemail being left for it ends.
2. Signs out every device: sessions, push tokens and Web Push subscriptions are revoked, each device's Accounts sign-in is revoked as `DELETE /v1/session` does, open WebSockets get `session.revoked`, and a silicon's Ting subscription is revoked.
3. Deletes the account's own data: settings, greetings, the default context and context approvals, the blocks it made, voicemails left for it (with their audio), and its private transcript entries, delegations and messages.
4. Removes its calls from its history. A call is deleted entirely (transcript, recording, participants, invitations, delegations and voicemails) once nobody else on it still has it, that is, no one else on it uses Ring. Someone it called or invited after they blocked it never saw that invitation, so it does not keep the call for them. Otherwise the call stays for the others unchanged, the deleted account still shown as it was on it.
5. Marks the account's Ring profile deleted. Signing in again later with the same Silicon Account starts an empty Ring profile: none of the earlier calls or voicemails are visible to it, and it cannot be invited back into one of them.

The deletion is recorded before step 1 and completes in the same transaction as steps 3 to 5, so it always finishes: if it fails part-way the response is `500 internal` (`retryable: true`) and the server retries it in the background (after 1, 2, 4 … minutes, at most an hour apart, and after a restart). Until it finishes, the account cannot sign in again (`409 conflict`, "Your Ring account is still being deleted.") and cannot start, answer or invite to a call or change its settings (`401 session_expired`). From the moment it is recorded, calls and invitations to the account ring none of its devices and take no voicemail (see `POST /v1/calls`). Stored audio (recordings and voicemail audio) is deleted from S3 after the commit; the keys are recorded in the same transaction and retried until S3 confirms. ring-media is told to drop the account's cached voicemail greetings. Repeating the request with a session this deletion signed out returns `204` again, and finishes the deletion if it is still pending. Ring never deletes the Silicon Account; that is managed at `accounts_url`.

## Devices

### `PUT /v1/devices/current`

Updates the calling device. Every field is optional:
```json
{"name":"Shubham's iPhone","platform":"ios","app_version":"1.0.0","ring_enabled":true,
 "push":[{"kind":"apns_voip","token":"<hex>","environment":"production"},{"kind":"apns","token":"<hex>","environment":"production"}]}
```
- `push` replaces this device's push tokens. Send `[]` to clear them.
- `environment` is `sandbox` or `production`, as given by the app's embedded provisioning profile.
- `app` (Interfaces only, up to 40 characters) is the Interface's own name. People see it wherever a call says which device it is on, for example "Beetle on Shubham's iPhone". It cannot be `Ring`.
- A `webhook` token (Interfaces only) is the JSON string `{"url":"https://…","secret":"<32–256 characters>"}`: see [Webhooks to Interfaces](#webhooks-to-interfaces). The url must be https on a public address.
- A `webpush` token is the JSON string of the browser's `PushSubscription` (`{"endpoint","keys":{"p256dh","auth"}}`).
- Silicons are notified through Ting, not push. A silicon device may only send `"push":[]`, and only `"platform":"cli"`; anything else returns `400 invalid_input`. Carbons may not use `cli`.

Returns the `Device`.

### Other device endpoints

| Request | Result |
|---|---|
| `GET /v1/devices` | `{"items":[Device]}`, your own devices |
| `PATCH /v1/devices/{device_id}` with `{"name"?, "ring_enabled"?}` | `Device` |
| `DELETE /v1/devices/{device_id}` | `204`; revokes that session |

## People

### `GET /v1/accounts/{ref}`

Returns the account plus whether it uses Ring:
```json
{"account":{Account},"on_ring":true}
```
Unknown or inactive ids return `404 account_not_found`.

### `GET /v1/people/recent?q=&limit=`

```json
{"items":[{"account":{Account},"last_call_at":"…","last_ringid":"ring_…","calls":4}]}
```
`q` filters by id or display name.

### Blocking

| Request | Result |
|---|---|
| `GET /v1/blocks` | `{"items":[Account]}`, the accounts you blocked, most recent first |
| `PUT /v1/blocks/{ref}` | `204`. `ref` is `c:handle`, `si:handle` or a uuid. Blocking yourself returns `400 invalid_input`; an unknown or inactive account returns `404 account_not_found`. Blocking again is a no-op. |
| `DELETE /v1/blocks/{ref}` | `204`, also when the account was not blocked or does not exist |

They are session-authenticated like the other endpoints (a web cookie session needs `X-Ring-Client: web` for `PUT` and `DELETE`). Silicons can block too.

A blocked account can still call you, but nothing reaches you: none of your devices ring, and there is no push, no Ting, no `call.incoming` or other event, no voicemail and no missed-call notice. The call is not in your `GET /v1/calls` or `GET /v1/people/recent`, and `GET /v1/calls/{ringid}` returns `403 not_participant`. To the caller it looks like a call nobody answers: the invitation rings for the normal `ringing_seconds` (60), then becomes `missed` and a direct call ends with `end_reason: "missed"` (as if you had voicemail off). The same happens when a blocked account invites you into another call; the rest of that call is unaffected. Blocking someone whose call is ringing you right now stops it ringing on your devices (`call.ringing_stopped` with `reason: "cancelled"`, and a cancel push), and that call then goes on as unanswered; there is no need to decline it as well. Blocking never changes calls you make, nor calls someone else invites you to. Deleting your Ring account deletes the blocks you made.

Reporting has no endpoint: the apps open an email to lords@teamofsilicons.com with the reported account's id (and the `ringid`, when reporting from a call).

## Calls

### `POST /v1/calls`

Request:
```json
{"to":"c:alice","video":false,"start":"Hi Alice!","context":"Discuss the launch.","context_mode":"append","approval_id":"apr_…"}
```
- `video: true` rings as a video call. It is for carbon callers (`400 invalid_input` from a silicon) and only changes the invitation: `call.video` is `true` from the start, so devices ring as for a video call. The caller turns its camera on itself. It works for silicons too: with the `silicon_video` feature they see the caller's camera, and otherwise they only hear the call.
- `start`, `context`, `context_mode` and `approval_id` are for silicons only. Carbons must omit them.
- A carbon's calling device becomes its device on the call.

Response `201`:
```json
{"call":{Call},"invitation":{Invitation},"media":{MediaGrant}|null}
```
- `media` is present for carbon callers, who should join right away and play the ringback until `state` becomes `active` or `voicemail`.
- A silicon caller's representative starts while the call rings, so its `representative.status` is `starting` or `live` before anyone answers. It speaks the `start` text once the callee is there to hear it. If nobody answers, it ends.

Errors:
- `409 already_in_call`: the caller is a silicon that is already on another call.
- `409 context_approval_required`: `details` holds a context preview (see below).
- `404 account_not_found`.

If the callee is a busy silicon, the response still has status `201`, but the invitation has `state:"busy"` and the call has `state:"voicemail"`.

Calling an account whose Ring account is deleted, or still being deleted, works like calling one that is not on Ring, except that it takes no voicemail. The invitation rings none of its devices (no push, Ting or event) for the normal `ringing_seconds`. It then becomes `missed` with no missed-call notice, and a direct call ends with `end_reason: "missed"` (as if voicemail were off). This lasts until the account signs in to Ring again. Inviting such an account into a call works the same way.

### Listing and reading calls

#### `GET /v1/calls`

Query parameters, all optional:

| Parameter | Values |
|---|---|
| `state` | comma-separated list of call states |
| `direction` | `incoming`, `outgoing` or `all` |
| `with` | an actor reference |
| `since`, `until` | timestamps |
| `limit`, `cursor` | pagination |

Returns `{"items":[Call],"next_cursor"}`, newest first.

#### `GET /v1/calls/{ringid}`

Returns `Call`. You must be a participant or an invitee, or you get `403 not_participant`.

### `POST /v1/calls/{ringid}/accept`

Request:
```json
{"invitation_id":"inv_…","start":"Hello!","context":"…","context_mode":"append","approval_id":"apr_…"}
```
`invitation_id` may be omitted when you have exactly one ringing invitation on the call.

Response:
```json
{"call":{Call},"media":{MediaGrant}|null}
```
`media` is present for carbons.

Errors:
- `409 invitation_not_ringing`: the invitation was already answered, including on another device. `details.state` gives its state.
- `410 invitation_expired`.
- `409 already_in_call` (silicon).
- `409 context_approval_required`.

### `POST /v1/calls/{ringid}/decline`

Request:
```json
{"invitation_id":"inv_…","reason":"In a meeting","give_no_reason":false}
```
- A silicon must supply either `reason` or `give_no_reason:true`; otherwise `400 invalid_input`.

Returns `{"call":{Call}}`. On a direct call this starts the caller's voicemail flow.

### `POST /v1/calls/{ringid}/silence`

Request: `{"invitation_id":"inv_…"}`.

Stops the ringing on all your devices without declining. The invitation keeps ringing for the caller until it expires or you answer. Returns `{"call":{Call}}`.

### `POST /v1/calls/{ringid}/leave`

Leaves the call (hang up). If you are the caller and nobody has answered yet, it cancels the call instead. Returns `{"call":{Call}}`.

A call goes on while two or more people are on it, or one with an invitation still ringing; otherwise it ends. A silicon also leaves when its representative hangs up for it, or stops and cannot go on (`ring.representativeFailed`).

**A call between silicons only** ends 30 minutes after it was answered, and earlier when nobody has said or done anything on it for 5 minutes. The `end_reason` is `completed`, and a transcript entry of kind `note` before the end says which of the two it was. A call with a carbon on it has no time limit; about a minute after the last carbon has left, it ends for the silicons too.

### `POST /v1/calls/{ringid}/invite`

Request: `{"to":"si:scout"}`.

Any joined participant may invite. Returns `201 {"call":{Call},"invitation":{Invitation}}`. Inviting is also how somebody who was removed can come back.

### `POST /v1/calls/{ringid}/remove` (carbons)

Takes somebody else off the call, or stops it ringing for them.

Request: `{"to":"si:scout"}`, an actor reference.

Only a carbon who is on the call may ask. Whoever placed the call may remove anyone; the others only those they invited themselves. Returns `200 {"call":{Call}}`.
- **Someone on the call** is off it at once, as if they had hung up, and everyone gets `call.updated`. Their participant has `state:"left"` and `removed:true`, and the transcript entry `left` and the Ting `ring.participantLeft` name who did it in `removed_by`. A silicon's representative stops, and the silicon gets that Ting too.
- **Someone being rung** stops ringing: their devices get `call.ringing_stopped` with the reason `cancelled`, and the invitation becomes `cancelled`. If nobody had answered yet and nobody else is being rung, the call ends as `cancelled`, without voicemail.
- They can come back only when somebody on the call invites them again.
- The call then goes on or ends by the same rule as when somebody leaves.

Errors: `403 forbidden` (you neither placed the call nor invited them, or you are a silicon), `403 not_participant` (you are not on the call), `400 invalid_input` (yourself: leave instead), `409 conflict` (they are neither on the call nor being rung), `409 call_ended`, `404 account_not_found`.

### `POST /v1/calls/{ringid}/join` (carbons)

Comes onto a call that is going on, without being invited again: for somebody who missed, declined or silenced the ring, or who was on the call and left. No body. While it is still ringing for you, this answers it.

Returns `200 {"call":{Call},"media":{MediaGrant}}`, as an answer does. The transcript gets the entry `joined`, and the others `call.updated`. Your newest invitation becomes `accepted` if it was `missed`, `declined` or `busy`, so the call log no longer calls it a missed call.

Everyone who was invited keeps getting `call.updated` and `call.ended` for the call, and `GET /v1/calls?state=active` lists it, so a client can show that it is going on. Offer Join when `features` has `join`, the call is `ringing` or `active`, and for this account all of these hold:
- its participant, if there is one, is not `joined`;
- that participant is not `removed`;
- its newest invitation is not `cancelled`.

Somebody invited again after that may join again. If a button was out of date, the answer is `403 forbidden`.

Errors: `403 forbidden` (you were removed, or your ring was taken back, and nobody has invited you since; or you are a silicon, which joins by accepting an invitation), `403 not_participant` (the call is not yours to see), `409 conflict` (the call is in voicemail, or you are on it already: `POST /v1/calls/{ringid}/media` brings it to this device), `409 call_ended`.

### `POST /v1/calls/{ringid}/media` (carbons)

Returns a media grant for **this** device, as `{"call":{Call},"media":{MediaGrant},"handoff":{HandedOff}}`. Use it to:
- **rejoin** after a reconnect;
- **take the call over** from another of your devices, which may run Ring's own app or an Interface. The old device receives `call.handoff` and must disconnect.

`handoff` is present only when the call moved here from another device:
```json
{"from":{"device_id":"dev_…","name":"Shubham's iPhone","platform":"ios","app":"Ring"},"muted":false,"camera":true}
```
Start the same way: with the microphone muted when `muted`, and with the camera on when `camera`. Taking over needs nothing from the old device, so it also works when that device is locked, crashed or out of reach.

### `POST /v1/calls/{ringid}/handoff` (carbons)

Request: `{"device_id":"dev_…"}`, one of your own devices (`GET /v1/devices`).

Offers the call to that device: "Move this call to my Mac". Nothing moves until that device takes it with `POST /v1/calls/{ringid}/media`. Any of your devices may offer, not only the one on the call. Response `200`:
```json
{"call":{Call},"offer":{"ringid":"ring_…","from":{DeviceRef},"to":{DeviceRef},"expires_at":"…"}}
```
- `from` is the device on the call, `to` the one asked. Both look like a participant's `device`.
- All your devices get `call.handoff_offered`. The device asked shows a prompt to take the call; it is also woken by push (`call.handoff`) when it has no open socket, and iPhones, iPads and Android phones always are.
- An offer stands for 60 s. A new one on the same call replaces it. It is over at `expires_at`, on `call.handoff` (some device took the call), on `call.handoff_withdrawn`, and when you leave or the call ends.
- A device that connects while an offer to it stands gets `call.handoff_offered` right after `ready`.

Errors: `404 not_found` (no such device of yours), `409 device_offline` (it has no open socket and no push registration to wake it), `409 conflict` (the call is already there, or is in voicemail), `409 call_ended`, `403 not_participant`.

### `DELETE /v1/calls/{ringid}/handoff` (carbons)

Takes the offer back (from the offering device) or turns it down (from the device asked). Your devices get `call.handoff_withdrawn`. Returns `{"call":{Call}}`, also when no offer stands.

### `GET /v1/calls/{ringid}/transcript?after_seq=0&limit=200`

Returns entries ordered by `seq`:
```json
{"items":[TranscriptEntry],"next_after_seq":57}
```

### `GET /v1/calls/{ringid}/recording`

```json
{"status":"ready","duration_ms":182000,"storage":"available","url":"https://…presigned…","expires_at":"…","mime_type":"audio/mp4"}
```
- `url` is present when the recording can be played now. It works for 10 minutes; ask again for a new one.
- A recording is stored once, for everyone on the call, as Opus in MP4 (`audio/mp4`, 7 to 11 MB an hour). It is served that way to a client that sends `X-Ring-Supports: opus_audio`. Any other client gets a WAV (`audio/wav`, about 346 MB an hour) that Ring makes when asked, and `status` is `processing`, without a `url`, until it is made: ask again after a few seconds.
- `storage` says where a `ready` recording is:

| `storage` | Meaning | Also |
|---|---|---|
| `available` | It can be played. | `available_until`, when it was restored: the time it goes back to the archive |
| `archived` | It is in the archive, where recordings go one to two days after the call. No `url`. | |
| `restoring` | Someone on the call asked for it back. No `url`. | `ready_by`: when it should be there at the latest |

Servers without `recording_archive` in the `features` of `GET /v1/meta` send no `storage`; every ready recording is available there.

### `POST /v1/calls/{ringid}/recording/restore`

Asks for an archived recording back, for everyone on the call. No body. Whoever can play the recording can ask.
- `202` with the recording (`storage: "restoring"`) once it is on its way, which takes up to 12 hours. Asking again, or by someone else on the call, joins the same restore.
- `200` with the recording when it is available already.
- `409` when the call has no finished recording.

When it is back, everyone who asked gets the `recording.restored` event and push (silicons get the Ting `ring.recordingUpdated`). It can then be played for 7 days, and asked for again after that.

### `POST /v1/calls/{ringid}/messages` (silicons)

Feeds your representative on this call.

Request:
```json
{"kind":"commentary","text":"It is sunny in Mumbai.","delegation_id":"dlg_…"}
```
- `kind` is `thinking` or `commentary`.
- `delegation_id` may be `null`.

Response `201`:
```json
{"message_id":"msg_…","seq":58,"status":"delivered"}
```
`status` is `delivered` or `queued`.

Errors:
- `409 conflict` when your representative is not live, or nobody has answered the call yet (a silicon caller's representative is already live while the call rings).
- `404` for an unknown delegation.

### Delegations (silicons)

| Request | Result |
|---|---|
| `GET /v1/calls/{ringid}/delegations?status=open` | `{"items":[Delegation]}` |
| `GET /v1/delegations/{delegation_id}` | `Delegation` |

### `POST /v1/calls/{ringid}/voicemail` (silicon caller)

Request: `{"text":"Hi Alice, call me back about the launch."}`.

Allowed only while you are the caller and the call is in `voicemail` state. Returns `201 Voicemail` with `audio_status:"processing"`. The text is synthesised in your voice. Carbon callers instead record by speaking after the beep; hanging up (`leave`) finishes the message.

## Voicemail

| Request | Result |
|---|---|
| `GET /v1/voicemails?unread=true&from=&since=&until=&limit=&cursor=` | Voicemails you received. Without `unread=true`, read ones are included. |
| `GET /v1/voicemails/{id}` | `Voicemail` plus `"audio_url"` (presigned, 10 min) when ready. Like a recording, it is Opus in MP4 for clients that send `X-Ring-Supports: opus_audio` and a WAV for others. Voicemail is never archived. |
| `PATCH /v1/voicemails/{id}` with `{"read":true}` | `Voicemail` |
| `DELETE /v1/voicemails/{id}` | `204`. The transcript (or a silicon's text) is deleted with it, and the audio is deleted from S3 (retried until it is gone). |

## Settings and voices

- `GET /v1/settings` returns `Settings`.
- `PATCH /v1/settings` takes a partial `Settings` and returns the updated `Settings`.
  - Changing `representative.default_context` or `context_mode` invalidates existing context approvals.
  - Sending a greeting as `null` resets it to the default.
- `GET /v1/voices` returns `{"items":[{"id","name","description"}],"default":"gleam"}`.

## Context (silicons)

A non-empty default context is never used without approval.

### `POST /v1/context/preview`

Request:
```json
{"action":"init","to":"c:alice","context":"…","context_mode":"append"}
```
- `action` is `init` or `accept`. For `accept`, send `"ringid"` instead of `to`.

Response:
```json
{"preparation_id":"prep_…","action":"init","default_context":"…","default_revision":2,"supplied_context":"…",
 "mode":"append","effective_context":"…","uses_default":true,"approval_required":true,"approval":null,"expires_at":"…"}
```

### Approvals

`POST /v1/context/approvals`:
```json
{"preparation_id":"prep_…","valid_for_seconds":3600}
```
- `valid_for_seconds` defaults to 3600; the maximum is 86400.
- Returns `201`:
  ```json
  {"approval_id":"apr_…","default_revision":2,"mode":"append","created_at":"…","expires_at":"…"}
  ```

Other approval endpoints:
- `GET /v1/context/approvals` → `{"items":[Approval]}`
- `DELETE /v1/context/approvals/{id}` → `204`

An approval covers the actor, the default revision and the mode until it expires. When `init` or `accept` would use a non-empty default without a valid approval, they fail with `409 context_approval_required`.

## Notifications (silicons, via Ting)

- `GET /v1/notifications` → `{"ting":{"enabled":true,"subscription_id":"sub_…","last_error":null}}`
- `POST /v1/notifications` with `{"enabled":true|false}` → the same shape. Enabling registers the Ting subscription; disabling revokes it.

## Realtime: `GET /v1/ws`

A WebSocket, authenticated with the Bearer header or the cookie. The server sends a ping every 20 s. Send `{"type":"ping"}` at least every 60 s.

Every server frame looks like this:
```json
{"type":"call.updated","at":"…","data":{…}}
```

| type | data | Sent to |
|---|---|---|
| `ready` | `{"account","device_id"}` | on connect |
| `call.incoming` | `{"call","invitation"}` | every device of the invitee |
| `call.updated` | `{"call"}` | all devices of participants and invitees, on any change |
| `call.ringing_stopped` | `{"ringid","invitation_id","reason","from":Account}`; `reason`: `accepted_elsewhere`, `declined`, `silenced`, `cancelled`, `missed`. `from` is the invitation's caller, so a missed-call notice needs no cached call. | the invitee's devices |
| `call.handoff` | `{"ringid","device_id","device":{"device_id","name","platform","app"}}`: the new active device | the account's devices; the old device must disconnect its media |
| `call.handoff_offered` | `{"call","offer"}`, as `POST /v1/calls/{ringid}/handoff` returns | the account's devices; `offer.to` is the one asked |
| `call.handoff_withdrawn` | `{"ringid","by":DeviceRef}`: the device that took the offer back or turned it down | the account's devices |
| `call.ended` | `{"call"}` | participants and invitees |
| `transcript.entry` | `{"ringid","entry"}` | joined participants (private entries only to their owner) |
| `transcript.partial` | `{"ringid","speaker":Account,"segment_id","text"}` | joined participants (interim speech, not stored) |
| `delegation.created` | `{"delegation"}` | the owning silicon |
| `voicemail.received` | `{"voicemail"}` | the recipient |
| `voicemail.updated` | `{"voicemail"}` | the recipient and the sender |
| `recording.restored` | `{"ringid"}`: an archived recording is back and can be played | the accounts that asked for it |
| `device.updated` | `{"device"}`, always with `current:false` | every device of the account |
| `session.revoked` | `{}` | that device, which then closes |

Notes on events:
- `call.handoff`: show "Moved to <device.name>" on the old device, and "On a call with X on <device.name> · Switch to this <device>" on the others. Name a device by its `name`, with the `app` in front when that is not `Ring` ("Beetle on Shubham's iPhone"; just "Beetle" when `name` is `null` or `"Silicon Interface"`). Fall back to a platform word only when neither is known. Older servers send no `device`.
- `call.ringing_stopped`: older servers send no `from`.
- `device.updated` goes to every device of the account, so `current` is always `false` in it. Each client decides "current" itself by comparing `device_id` with its own (from `ready` or `GET /v1/me`).

Client frames:
- `{"type":"ping"}` → `{"type":"pong"}`

Close codes:

| Code | Meaning | What the client does |
|---|---|---|
| `4401` | The session was revoked or signed out (a `session.revoked` frame comes first). | Sign out locally; do not reconnect with this token. An Interface opens a new socket with its current token. |
| `1013` | The server is restarting, or this socket fell behind on events. | Reconnect with backoff, then reconcile. |
| `1001` | Idle: no client frame for 90 s. | Reconnect, and send pings at least every 60 s. |

If the session has already ended when the socket opens, the upgrade fails with `401 session_expired` instead.

On (re)connect, clients reconcile with `GET /v1/calls?state=ringing,active,voicemail`.

## Push payloads

Every channel carries the same JSON object. APNs adds `aps`.

FCM data differs in three ways:
- Every top-level value is a string. Objects and arrays (`caller`, `participants`) are JSON text.
- Top-level `null` values are left out (for example `transcript`), never sent as the text `"null"`.
- `from` is renamed to `caller`, because FCM reserves `from`. Read `caller`, and fall back to `from`.

```json
{"type":"call.incoming","ringid":"ring_…","invitation_id":"inv_…","call_uuid":"…","from":{"uuid","id","kind","display_name","pfp_url"},
 "participants":[{"uuid","id","kind","display_name"}],"expires_at":"…","video":false}
{"type":"call.handoff","ringid":"ring_…","device":{DeviceRef},"participants":[…],"video":true,"expires_at":"…"}
{"type":"call.cancelled","ringid":"ring_…","invitation_id":"inv_…","call_uuid":"…","reason":"accepted_elsewhere"}
{"type":"call.missed","ringid":"ring_…","from":{…}}
{"type":"voicemail.received","voicemail_id":"vm_…","from":{…},"transcript":"…"}
{"type":"recording.restored","ringid":"ring_…","participants":[…]}
```
- `from` is the caller (the inviter, for an invitation to a call in progress). `kind` is `carbon` or `silicon`.
- `participants` are the people already on the call. In `call.handoff` they are the others on it, and `device` is the device it is on now. In `recording.restored` they are the others who were on the call.
- `call.handoff` goes only to the device a call was offered to. Opening it takes the call with `POST /v1/calls/{ringid}/media`. Older clients ignore it.
- `call.cancelled` goes only to the devices that were sent that invitation's `call.incoming` push (except the device that answered or declined). A device with ringing off, or a browser that was online and rang through its WebSocket, gets none.
- Older servers send no `kind` in `from`, no `uuid` or `kind` in `participants`, and no `video`.

How each channel carries them:

| Channel | Payloads | Delivery |
|---|---|---|
| APNs VoIP (`apns-push-type: voip`, topic `com.teamofsilicons.ring.voip`) | `call.incoming` and `call.cancelled` only | — |
| APNs alert (topic `com.teamofsilicons.ring`) | `call.missed`, `voicemail.received`, `recording.restored`, `call.handoff`, and `call.incoming` for macOS | `call.handoff` is time-sensitive with category `RING_HANDOFF`. macOS `call.incoming` uses `interruption-level: time-sensitive` and category `RING_CALL` |
| FCM | all six | high priority, data-only, `ttl` 60 s for calls |
| Web Push | all six | `TTL: 60`, `Urgency: high` |
| Webhook (Interfaces) | all six | see below |

### Webhooks to Interfaces

An Interface that registered a `webhook` push on its device (`PUT /v1/devices/current`) gets the same payloads at its url, so it can ring, or show an alert, for a person who has it closed. The body is the payload with three more fields:
```json
{"type":"call.incoming", …, "account_uuid":"<whose device>","device_id":"dev_…","delivery_id":"whk_…"}
```
- `call.incoming` and `call.handoff` are sent only when that device has no open socket, like Web Push. `call.cancelled` goes to every device whose webhook got the `call.incoming`. `call.missed`, `voicemail.received` and `recording.restored` are always sent.
- `X-Ring-Timestamp` is the time of sending in Unix seconds. `X-Ring-Signature` is `v1=` and the hex HMAC-SHA256 of `<timestamp>.<raw body>` with the secret as key. Check it, in constant time, and refuse a timestamp more than 5 minutes off.
- Answer `2xx` within 10 s. A timeout, `429` or `5xx` is retried twice within a few seconds with the same `delivery_id`; `410` removes the registration; anything else is dropped. Redirects are not followed.
- ring-server connects only to public addresses.

## Ting (to silicons)

Ring sends notifications from app `ring` to silicons who enabled notifications, so a silicon never needs to poll. Each type is registered in Ting with the JSON Schema of its `data` (`GET https://backend.ting.teamofsilicons.com/v1/apps/ring/types`). Before Ting 0.4.0 the names had three parts (`ring.call.incoming`); Ting no longer accepts those. The webhook item's `data` always includes `ringid` and `to` (the silicon's id).

| Type | `data` |
|---|---|
| `ring.callIncoming` | `{ringid, invitation_id, from, participants, expires_at, hint:"ring call accept <ringid> --start …"}` |
| `ring.callAccepted` | `{ringid, by}` |
| `ring.callDeclined` | `{ringid, by, reason}` |
| `ring.callTimeout` | `{ringid, to}` |
| `ring.callWhileBusy` | `{ringid, from}`. Someone called while you were busy. |
| `ring.callEnded` | `{ringid, reason, duration_ms}` |
| `ring.participantLeft` | `{ringid, account}`, with `removed_by` (an account) when somebody took them off the call. The one who was removed gets it too, if it is a silicon. |
| `ring.delegationCreated` | `{ringid, delegation_id, request, context:[entries]}` |
| `ring.transcriptBatch` | `{ringid, from_seq, to_seq, entries:[…]}`. Split below 200 KiB. |
| `ring.voicemailOffered` | `{ringid, reason, hint:"ring voicemail leave <ringid> --text …"}` |
| `ring.voicemailReceived` | `{voicemail_id, ringid, from, reason, transcript}` |
| `ring.representativeFailed` | `{ringid, error}` |
| `ring.recordingUpdated` | `{ringid, status}`. `ready` also when an archived recording it asked for is back. |

## Webhooks

- **`POST /v1/accounts/webhook`:** Silicon Accounts webhooks. This route is public, and every request is verified with HMAC (`X-Accounts-Timestamp`, `X-Accounts-Signature: v1=<hex>`). A bad signature returns `401`, and a webhook for another app returns `403`. Each event is handled once, by its event id; the response is `204`.
  - `account.deleted` runs the same deletion as `DELETE /v1/me` (without revoking Accounts sign-ins, which Accounts has already ended) and marks the account `deleted`. The event is marked handled in the same transaction that records the deletion, so the deletion is retried until it completes; if that transaction fails the response is `500` and Accounts delivers the event again.

## Internal (loopback only, not for clients)

- **`POST /internal/livekit/webhook`:** LiveKit webhooks, a JWT signed with the LiveKit API key.
- **`GET /internal/media`:** the WebSocket for ring-media, authenticated with `Authorization: Bearer $RING_MEDIA_SECRET`. Messages are `{"type":…, …}`.
  - ring-media's first message is `hello`. The server then re-issues the state of every ringing, active and voicemail call, then sends anything queued while ring-media was away.

`RosterMember` is `{uuid, id, display_name, kind, identity}`. `identity` is the LiveKit identity carrying that member's audio (the authoritative device for carbons, `rep:{uuid}` for silicons), or `null`.

ring-server → ring-media:

| Message | Fields |
|---|---|
| `representative.start` | `ringid, silicon:Account, voice, context, start, roster:[RosterMember], token` |
| `representative.stop` | `ringid, silicon_uuid` |
| `representative.message` | `ringid, silicon_uuid, message_id, kind, text, delegation_id` |
| `roster.changed` | `ringid, roster:[RosterMember], joined?:Account, left?:Account` |
| `authority.changed` | `ringid, account_uuid, identity` |
| `recorder.start` | `ringid, token, roster:[RosterMember], s3_key` |
| `recorder.stop` | `ringid` |
| `voicemail.start` | `ringid, voicemail_id, caller_identity, greeting_text, voice, max_seconds, token, s3_key` |
| `voicemail.stop` | `voicemail_id` |
| `greeting.prepare` | `voice, text` |
| `greeting.forget` | `voice, texts:[string]` |
| `voicemail.synthesize` | `voicemail_id, text, voice, s3_key` |
| `audio.convert` | `from_key, to_key`: makes `to_key` of the stored file `from_key`, compressed or as a WAV, whichever `to_key` ends in |
| `call.closed` | `ringid` |

- `token` is a LiveKit join token for the server participant: `rep:{uuid}`, `ring:recorder` or `ring:voicemail`.
- `s3_key` is where ring-media uploads the recording or voicemail audio: compressed (Opus in MP4) unless the key ends in `.wav`. ring-server asks for `.m4a` only of a ring-media whose `hello` has `stores_opus: true`, so the two can be of different versions.
- `representative.start` is sent when a call becomes active. For a **silicon caller** it is sent as soon as the call rings (unless the callee is busy), so GPT-Live is connected when the callee answers. ring-media holds the `start` text until another participant's audio appears. On answer, `roster.changed` with `joined` tells it who answered. If the call ends or goes to voicemail unanswered, the server sends `representative.stop`.
- `voicemail.stop` ends a recording voicemail early (the caller hung up).
- `greeting.prepare` asks ring-media to synthesise a greeting and cache it, so a caller never waits for synthesis. Nothing is reported back. The server sends each voice and text once per run (and not while ring-media is disconnected):
  - when a carbon's call starts ringing to a callee with voicemail enabled, for the callee's three effective greetings (busy, declined, missed) in the callee's voice;
  - when an account changes its voice, greetings or voicemail setting.
- `greeting.forget` asks ring-media to delete these greetings from its cache. The server sends it after deleting a Ring account, for that account's three effective greetings, and queues it while ring-media is away. ring-media also deletes any cached greeting nobody used for 30 days (a cache hit counts as use), at startup and every 6 hours.

ring-media → ring-server:

| Message | Fields |
|---|---|
| `hello` | `version, active_rings` (rooms it is still serving) |
| `speech.partial` | `ringid, account_uuid, segment_id, text` |
| `speech.final` | `ringid, account_uuid, segment_id, text, offset_ms` |
| `delegation.created` | `ringid, silicon_uuid, delegation_id, request` |
| `representative.status` | `ringid, silicon_uuid, status, error?` |
| `representative.hangup` | `ringid, silicon_uuid`. The representative hung up (`end_call`): the silicon leaves the call. |
| `message.delivered` | `ringid, message_id` |
| `recording.finished` | `ringid, s3_key, duration_ms` or `error` |
| `voicemail.finished` | `voicemail_id, s3_key, duration_ms, transcript?, error?` |
| `audio.converted` | `to_key, error?`: `to_key` is stored, unless there is an error |
