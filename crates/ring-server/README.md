# ring-server

Last updated: 2026-12-26

The control plane of Silicon Ring: one Rust program (axum) that owns every account, device, call and
voicemail, and tells everybody else what to do. The apps, the web app and the `ring` CLI call its HTTP API
and listen on its WebSocket; `ring-media` takes orders from it; Silicon Accounts and LiveKit send it webhooks.
It never touches audio.

There is no OpenAPI file. The contract is [`udd/api.md`](../../udd/api.md), and its types are in
[`ring-proto`](../ring-proto).

## How it works

`main.rs` reads the settings, opens the database (running any new migration), **ends every call left over
from before the restart**, starts the background workers and listens.

A request goes through:

1. `router.rs`: the full list of routes, CORS, a 1 MiB body limit, and `Cache-Control: no-store`.
2. `extract.rs`: who is asking. A bearer token is a Ring session, or an access token that Accounts issued for
   Ring to a Silicon Interface (`interface.rs`). The web app uses the `ring_session` cookie, and then every
   change also needs the header `X-Ring-Client: web`.
3. `idempotency.rs`: for creating calls, invites, messages and voicemail, a retry with the same
   `Idempotency-Key` gets the first answer again for 24 hours.
4. The handler. Failures become the one error shape in `error.rs`.

**A call** lives in `calls/engine.rs`. Every change takes that call's own lock, runs in one database
transaction, and only after the commit sends its effects: WebSocket events (`realtime.rs`), pushes to phones
and browsers (`push.rs`, `webpush.rs`, `webhook.rs`), notifications to silicons (`ting.rs`) and commands to
ring-media (`media.rs`). `calls/handoff.rs` offers a call to another device of the same person.

Main groups of addresses:

| Address | What it does | File |
|---|---|---|
| `/healthz`, `/health`, `/readyz`, `/v1/meta`, `/v1/interface.md` | health, readiness, what this server supports, the guide for Interfaces | `router.rs` |
| `/v1/auth/…`, `/v1/me`, `/v1/session`, `/v1/devices…` | sign-in, sign-out, devices, deleting a Ring account | `sessions.rs`, `deletion.rs` |
| `/v1/calls…`, `/v1/people/recent` | place, standby (silent pre-connect while ringing), answer, decline, leave, invite, move, list calls | `calls/` |
| `/v1/calls/{id}/transcript`, `/messages`, `/delegations` | what was said, and talking to a representative | `transcript.rs` |
| `/v1/calls/{id}/recording…` | listen to a recording, ask for it back from the archive | `recordings.rs` |
| `/v1/voicemails…` | voicemail | `voicemail.rs` |
| `/v1/settings`, `/v1/voices`, `/v1/context/…` | settings, voices, the silicon's default context | `settings.rs` |
| `/v1/accounts/{ref}`, `/v1/blocks…`, `/v1/notifications` | look somebody up, block, Ting on or off | `accounts.rs`, `blocks.rs`, `ting.rs` |
| `/v1/ws` | live events | `realtime.rs` |
| `/v1/accounts/webhook` | signed events from Silicon Accounts | `hooks.rs` |
| `/internal/…` | ring-media and LiveKit, on this host only; Caddy never forwards it | `media.rs`, `hooks.rs` |

Workers that run all the time: the Ting outbox and transcript batches, unfinished account deletions, restores
from the recording archive, compressing the oldest recordings, and an hourly clean-up.

## Run and test

```sh
cp .env.example .env.local     # at the top of the repository; fill it in, never commit it
set -a; . ./.env.local; set +a
cargo run -p silicon-ring-server            # http://127.0.0.1:8765/healthz
cargo test --locked -p silicon-ring-server  # unit tests; no network needed
cargo clippy --locked -p silicon-ring-server --all-targets -- -D warnings
```

It needs a LiveKit server and an app secret from Silicon Accounts to start a real call. The release build for
the host is `scripts/build-linux-server.sh`.

## Settings and addresses

Everything comes from environment variables, read once in `config.rs`; a missing required one stops the
program with a clear message. [`.env.example`](../../.env.example) lists and explains each. The ones to know:

- `RING_BIND`, `RING_DATA_DIR`: where it listens and keeps its data.
- `SILICON_RING_BACKEND_URL`, `SILICON_RING_URL`: its own address and the web app's. Only that site may call it
  from a browser; `RING_ALLOWED_ORIGINS` adds others.
- `SILICON_ACCOUNTS_BACKEND_URL`, `SILICON_TING_BACKEND_URL`: the other services it calls. The defaults are in
  `crates/ring-proto/src/endpoints.rs`. The sign-in page is read from Accounts' `/.well-known/openid-configuration`.
- `RING_LIVEKIT_*`, `RING_MEDIA_SECRET`: the media side.
- `RING_APNS_*`, `RING_FCM_*`, `RING_VAPID_*`, `RING_S3_*`: optional. Without them that kind of push, or
  recordings, is off.

## Where data is kept

- **SQLite**, `ring.sqlite3` in `RING_DATA_DIR` (default `/var/lib/ring`), with its migrations in `db.rs`.
- **S3**: recordings, voicemail and backups. The database keeps only the file's key.
- Accounts' refresh tokens are encrypted with `RING_ENCRYPTION_KEY`; Ring's own session tokens are stored
  only as hashes.

## Things that surprise people

- **A restart ends live calls**, and no script checks for them first. See `docs/operations.md`.
- Changing `RING_ENCRYPTION_KEY` signs everybody out.
- People are keyed by their Accounts `uuid`. `c:alice` can change and is only for finding and showing them.
- Each sign-in remembers which Accounts issued it. With another Accounts address those sign-ins stop counting, and
  their tokens are never sent to the new one.
- It serves no pages. The web app runs on Vercel.
- Never edit a migration that has been released: add a new one at the end of the list.
- A silicon has no WebSocket ringing: it hears about calls through Ting.
- A blocked caller sees a normal unanswered call. Code that lists calls or sends events must keep hiding it.
- The caller's address comes from `X-Forwarded-For` only when the request arrives from this host (Caddy).
