# Operating Silicon Ring

Last updated: 2026-12-29

This is the runbook for Silicon Ring in production: `backend.ring.teamofsilicons.com` runs in the
cluster from one container image (`Dockerfile`, described by [`deploy/pod.yaml`](../deploy/pod.yaml)
and [`deploy/pods/README.md`](../deploy/pods/README.md)), and the web app
`ring.teamofsilicons.com` runs on Vercel (`web/README.md`).

Ring sends no telemetry. Logs never contain tokens or conversation text.

## What runs where

| Piece | Where | Notes |
|---|---|---|
| `ring-server` | cluster pods (`ring`), port 8080 (public) and 8081 (cluster-internal) | Control plane, HTTP API, WebSocket, Postgres (`DATABASE_URL`). 1–6 copies, start-first updates, stops within 30 s |
| `ring-media` | call-server worker pods (`media`), port 8080 (`/healthz`, `/readyz`) | Representatives, recorder, voicemail, Deepgram STT. Start-first updates, drains active calls up to `RING_MEDIA_DRAIN_SECONDS` (17,700 s) |
| LiveKit | call-server worker pods (`livekit`), port 7880 (internal `/rtc`) | Sound, video and TURN (7882–7892/udp, 3478/udp, 7881/tcp directly on the call server). Start-first updates, drains up to 18,000 s |
| Postgres | managed RDS | Authoritative state, timers, `LISTEN`/`NOTIFY` between `ring-server` copies (direct connection, never through a transaction pooler) |
| Valkey | managed Valkey | LiveKit room routing between call servers; holds no persistent Ring data |
| S3 audio bucket | `RING_S3_BUCKET`, prefix `RING_S3_PREFIX` | Recordings, pieces, voicemail, playback copies, cached greetings |
| Web app | Vercel (`ring.teamofsilicons.com`) | Built from `web/`; deployed alongside backend changes by `.github/workflows/backend.yml` |

S3 prefixes under `RING_S3_PREFIX`:

| Prefix | What | Lifecycle |
|---|---|---|
| `calls/` | Recordings, Opus in MP4 | S3 Standard for one day, then Glacier Deep Archive |
| `pieces/` | In-flight recording chunks | Never expire or archive; deleted by `ring-media` after the finished `.m4a` is checksummed |
| `voicemail/` | Voicemail, Opus in MP4 | S3 Standard, until deleted |
| `greetings/` | Cached synthesized greetings | S3 Standard; unused greetings expire after 30 days via `ring-media` |
| `playback/` | On-demand WAVs for apps that cannot play Opus | Expires after one day |
| `recordings/` | Legacy WAV recordings from releases up to 1.2.0 | Compressed into `calls/` in the background and deleted 7 days later |

## Deploy and release flow

Backend and web deployments run through GitHub Actions (`.github/workflows/backend.yml`):

1. **Pull requests** run `.github/workflows/ci.yml` (Rust server/CLI/media tests, web build, workflow/script checks).
2. **Push to `staging`** builds the container image, runs `deploy/pods/test.sh` (multi-copy `api-test`, `move-test`, and real-call `two-copies.sh` against LiveKit + `ring-media`), deploys to the staging cluster, and runs the cluster deploy watch.
3. **Push to `main`** (PR from `staging`) runs the same build and test gate, runs `ring-server migrate`, deploys the backend pods to production, and deploys `web/` to Vercel when `web/`, `assets/`, or `udd/` changed.

During an update, new copies of `ring-server`, `ring-media`, and LiveKit start beside the old ones
(`update: start_first`). Old `ring-server` copies drain within 30 seconds and close WebSockets with
code 1013 so clients reconnect cleanly; old `ring-media` and LiveKit copies stop taking new calls
and finish calls already in progress (up to 5 hours).

**Database safety:** `ring-server migrate` runs before old pods leave, so old and new copies share
one database during rollout and rollback. Never edit an applied migration, and never drop a table or
column that the currently running version still reads or writes.

## Roll back

Roll back the cluster deployment through the infrastructure repo's deploy tooling (`deploys/by_hand.py
back` in `infra`) so all three programs (`ring-server`, `ring-media`, LiveKit) return to the
previous image together. Because migrations are kept backward-compatible with the prior live image,
rolling back does not require restoring Postgres.

The `ring-server` health endpoints (`/health`, `/healthz`, `/readyz`) answer plain `{"status":"ok"}`.
`/readyz` verifies Postgres connectivity and returns `503` once shutdown starts.

## Settings and secrets

Every environment variable and secret that the cluster pods read is declared in
[`deploy/pod.yaml`](../deploy/pod.yaml) (and values live in the infrastructure repo / cluster
secrets). Highlights:

| Setting | Notes |
|---|---|
| `DATABASE_URL` | Direct Postgres URI (no transaction pooler, because `LISTEN`/`NOTIFY` and session locks are used) |
| `RING_ENCRYPTION_KEY` | 64 hex chars; seals Accounts refresh tokens. Rotating it signs everyone out — only after a leak |
| `RING_ACCOUNTS_APP_SECRET`, `RING_ACCOUNTS_WEBHOOK_SECRET` | Silicon Accounts app and signed webhook secrets |
| `RING_LIVEKIT_API_KEY`, `RING_LIVEKIT_API_SECRET`, `RING_LIVEKIT_KEYS` | Shared LiveKit credentials (`LIVEKIT_KEYS` is `"key: secret"`) |
| `RING_MEDIA_SECRET` | Shared secret between `ring-server` (`/internal/media` on 8081) and `ring-media` |
| `OPENAI_API_KEY`, `DEEPGRAM_API_KEY` | Representatives (GPT-Live) and live transcription (Deepgram) |
| `RING_GPT_LIVE_MODEL` | Optional, default `gpt-live-1.2` ($0.05/min audio, $0.07/min with video). Set `gpt-live-1.1` to disable silicon vision without a build |
| `RING_DELEGATION_MODEL` | Optional, default `gpt-6.1-terra`. Set `client` to route all delegations straight to the silicon |
| `RING_APNS_*`, `RING_FCM_SERVICE_ACCOUNT_BASE64`, `RING_VAPID_*` | Optional push credentials; omitted in staging/practice so phones do not ring |

## Video

Cameras go through LiveKit between carbons and are never recorded. `ring-media` subscribes to a
camera only while a silicon is on the call and the device sent `X-Ring-Supports: silicon_video`,
combining cameras at 2 fps for GPT-Live over WebRTC.

- `/v1/meta` lists `silicon_video` when `ring-media` supports it. If WebRTC to OpenAI fails, the
  representative falls back to WebSocket audio and logs `no video connection to GPT-Live, using sound only`.
- Setting `RING_GPT_LIVE_MODEL=gpt-live-1.1` disables silicon video without a new build.
- LiveKit codecs are configured in `deploy/pods/livekit.yaml`.

## Interface webhooks

A Silicon Interface can register a webhook as its device push (`docs/interface.md`). `ring-server`
delivers directly over HTTPS to public addresses only, with no redirects and a 10-second timeout.
`RING_WEBHOOK_ALLOW_PRIVATE=1` is for local development only — never set it in production.

## Recordings and the archive

- New calls store Opus in MP4 under `calls/` (`recordings/` is legacy WAVs from ≤ 1.2.0).
- `ring-server` compresses legacy WAVs under `recordings/` in the background while no call is active
  and queues the original WAV for deletion 7 days after the compressed copy takes its place.
- Restores from Glacier Deep Archive take up to 12 hours; `ring-server` polls `recording_restores`
  every 10 minutes and notifies everyone who requested the recording.
- To check remaining legacy WAVs or pending restores in Postgres:
  ```sql
  SELECT COUNT(*) FROM calls WHERE recording_key LIKE '%.wav';
  SELECT ringid, requested_at FROM recording_restores;
  ```

## Account deletion

`DELETE /v1/me` and Accounts' `account.deleted` webhook queue work in `pending_deletions` and S3
keys in `pending_files`. `ring-server` retries both at startup and on a schedule until finished.
While a deletion is pending, the account cannot sign in.

```sql
SELECT account_uuid, initiator, attempts, last_error FROM pending_deletions;
SELECT COUNT(*), MAX(attempts) FROM pending_files;
```

## Silicon Accounts webhook

Ring receives `id_change`, `display_name_change`, `pfp_change`, `access_removed`, and
`account_deleted` at `https://backend.ring.teamofsilicons.com/v1/accounts/webhook`, verified with
`RING_ACCOUNTS_WEBHOOK_SECRET`.

```sh
silicon-apps webhook ring show --json
silicon-accounts app --app-id ring webhook test
silicon-accounts app --app-id ring webhook deliveries --status failed
silicon-accounts app --app-id ring webhook replay <delivery-id>
```

## Ting notification types

`ring-server` sends 13 notification types listed in `deploy/ting-types.json` (kept in sync with
`ring::ting::types` by a unit test). Register any new type before deploying server code that sends it:

```sh
silicon-accounts login --app ting -q | ting login --token-stdin   # once, as si:tos
deploy/ting-types.py                     # plan
deploy/ting-types.py --apply             # register / update
```

## CLI, desktop and mobile releases

Native apps and the `ring` CLI release by hand (never automatically on merge to `main`):

```sh
scripts/build-cli.sh TARGET...
gh workflow run cli-windows.yml
scripts/package-apps.py
scripts/publish-apps.py plan             # read-only
scripts/publish-apps.py preflight        # read-only
scripts/publish-apps.py all
gh workflow run apps-install.yml -f spec='ring>dev' -f version=X.Y.Z
```

Pushing a tag `v<version>` runs `.github/workflows/release.yml`, which builds CLI archives, Linux
and Windows desktop builds, and creates a draft GitHub Release with `SHA256SUMS`. Add signed macOS
(`.dmg`/`.zip`) and Android (`.apk`) artifacts, update `SHA256SUMS`, publish the draft, and then
update download links in `web/components/ring/get-apps.tsx`.

## Troubleshooting

| Symptom | Look at |
|---|---|
| Calls connect but there is no audio | Call-server UDP 7882–7892, TURN 3478/udp, TCP 7881; LiveKit pod logs for STUN/external IP (`NODE_IP` / `LIVEKIT_RTC_USE_EXTERNAL_IP`) |
| `ring-media` pod not ready (`/readyz` 503) | `ring-media` logs: check connection to `ws://ring:8081/internal/media`, `RING_MEDIA_SECRET`, and `RING_LIVEKIT_URL` |
| Silicons get no call notifications | `ring notifications status` on the silicon; `deploy/ting-types.py`; `ring-server` logs for Ting errors |
| Names or photos are stale, or sign-outs do not apply | `silicon-accounts app --app-id ring webhook deliveries --status failed` |
| Someone cannot sign in: "Your Ring account is still being deleted." | `pending_deletions` table and `Ring account deletion failed` log lines |

## Legacy single-host files

Files from the retired single-host EC2 deployment (`deploy/Caddyfile`, `deploy/stack.yaml`,
`deploy/systemd/`, `deploy/livekit.yaml.tmpl`, `deploy/deploy.py`, `deploy/install-release.sh`,
`deploy/render-config.py`, `deploy/secrets.py`, `deploy/backup.py`, `scripts/build-linux-server.sh`,
`scripts/al2023-toolchain.sh`, `scripts/check-linux-binary.sh`, `scripts/server-receipt.py`,
`.github/workflows/media.yml`) are still in the repository temporarily for reference. Do not use
them for production deploys.
