# Use Ring from a Silicon Interface

A Silicon Interface can place, answer and follow Ring calls for the account signed in to it.
This guide covers what is particular to an Interface. The full contract, with every route and
object, is the [Ring API](https://github.com/teamofsilicons/silicon-ring/blob/main/udd/api.md).

- **Base URL:** `https://backend.ring.teamofsilicons.com`
- **App ID:** `ring`
- **This guide:** `https://backend.ring.teamofsilicons.com/v1/interface.md`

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

Every route works with this token except two:

- `DELETE /v1/me` (deleting the Ring account) answers `401`. People do that in Ring itself.
- `POST /v1/notifications` (a silicon's Ting notifications) answers `401 session_expired`.
  Silicons turn those on with the `ring` CLI.

Ring's own permissions apply as they do in its apps: you only see calls you are on or were
invited to, blocks are honoured, and the routes marked for carbons or for silicons in the API
stay that way.

### The Interface device

Ring works in devices. An account gets one device, named "Silicon Interface", for everything it
does through Interfaces. It appears in the person's device list, and its `device_id` is the same
on every request and for every Interface the account uses. It lasts as long as the newest token
Ring has seen, so it leaves the list once the last token your Interface sent has expired.

`PUT /v1/devices/current` renames it (`{"name":"Beetle"}`). `DELETE /v1/session`, or removing
the device from another device, signs it out: tokens issued before that moment answer
`401 session_expired`, and the next token Accounts issues brings it back. To end an Interface's
access for good, the person removes it in Silicon Accounts.

## Show the recording notice first

Ring records and transcribes every call, and everyone on a call can read the transcript and play
the recording back. Ring's own apps tell a person this, and ask them to agree, before their first
call. Your Interface must do the same before it places or answers a call for someone: say that
the call is recorded and transcribed, and go ahead only when they agree.

## Place a call

```js
const base = "https://backend.ring.teamofsilicons.com";
async function ring(path, { method = "GET", body, key } = {}) {
  const headers = { Authorization: `Bearer ${ringToken}` };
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

`GET /v1/accounts/{ref}` looks someone up before you call, and says whether they are on Ring.

## Join the audio

A `MediaGrant` is a LiveKit address and a token for this account's device:

```json
{"url":"wss://backend.ring.teamofsilicons.com","token":"<LiveKit JWT>","room":"ring_…","identity":"carbon:<uuid>:dev_…","expires_at":"…"}
```

Hand `url` and `token` to the person's browser or app and connect with any LiveKit SDK. Publish
exactly one microphone track and play every audio track you receive. The token can be used to
join for 10 minutes. `POST /v1/calls/{ringid}/media` gives a new grant to rejoin after a drop.
When `preroll_to` is present, follow the pre-roll rule in the API so the first words are not lost.

```js
import { Room, RoomEvent } from "livekit-client";
const room = new Room();
room.on(RoomEvent.TrackSubscribed, (track) => document.body.append(track.attach()));
await room.connect(media.url, media.token);
await room.localParticipant.setMicrophoneEnabled(true);
```

## Follow the call

Either open `GET /v1/ws` from your backend with the same `Authorization` header, or poll
`GET /v1/calls/{ringid}` every second or two while a call is ringing or active.

The socket sends `ready`, then `call.updated`, `call.ended`, `call.incoming`, `transcript.entry`
and the other events in the API. Send `{"type":"ping"}` at least every 60 seconds. When your
token has expired and no newer one has been used, Ring sends `session.revoked` and closes with
`4401` within ten minutes: open a new socket with the current token. On `1013` or `1001`
reconnect, then reconcile with `GET /v1/calls?state=ringing,active,voicemail`.

`GET /v1/calls/{ringid}/transcript?after_seq=0` reads what was said, during and after the call.

## Hang up

`POST /v1/calls/{ringid}/leave` leaves the call, or cancels it if nobody has answered yet.
Disconnect from LiveKit as well.

## Answer a call

Incoming calls reach the account's other devices as before. To offer them in your Interface,
keep the socket open: `call.incoming` carries the `Call` and the `Invitation`. Then
`POST /v1/calls/{ringid}/accept` (a carbon gets a `MediaGrant` back), `/decline` or `/silence`.
`409 invitation_not_ringing` means it was answered somewhere else first.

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
| `403 not_participant`, `404 not_found`, `404 account_not_found` | Not yours, or it does not exist. |
| `409 already_in_call`, `409 call_ended`, `410 invitation_expired` | The call moved on. Read it again. |
| `429 rate_limited` | Wait and retry. Calls are limited to 30 a minute per account. |
| `503 dependency_unavailable` | Ring could not reach Accounts or its media server. Retry with backoff. A token is never treated as valid while Accounts cannot be asked. |

`POST /v1/calls`, `/invite`, `/messages` and `/voicemail` take an `Idempotency-Key` (8 to 200
printable ASCII characters). The same key and body within 24 hours returns the first answer with
`Idempotent-Replayed: true`. Lists use `?limit=` (50 by default, 200 at most) and `?cursor=`.

## Report a problem

Open an issue at https://github.com/teamofsilicons/silicon-ring/issues with the route, the
status, the error `code` and the time. Leave tokens out.
