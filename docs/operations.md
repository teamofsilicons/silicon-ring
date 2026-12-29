# Operating Silicon Ring

This is the runbook for the production service: one Graviton host in us-west-1 that serves
`backend.ring.teamofsilicons.com` (API and media). The web app, `ring.teamofsilicons.com`, runs on
Vercel (`web/README.md`) and never passes through the host. Every
command runs from the repository root on an operator machine with AWS credentials for the account
that owns the `silicon-ring` CloudFormation stack. Nothing here opens SSH: the host is administered
through SSM only.

Ring sends no telemetry. Logs stay in the host's journal (capped at 512 MB) and never contain
tokens or conversation text.

## What runs where

| Piece | Where | Notes |
|---|---|---|
| Stack `silicon-ring` | `deploy/stack.yaml` | EC2 t4g.small (the template defaults to t4g.medium; AL2023 arm64, IMDSv2, encrypted gp3 30 GiB), Elastic IP 13.57.4.48, S3 bucket `silicon-ring-assets-smdjuu0paizr`, the instance role, the security group |
| Runtime secret | Secrets Manager `silicon-ring/production` | One JSON object of environment variables, written by `deploy/secrets.py` |
| `caddy.service` | `/etc/caddy/Caddyfile` (`deploy/Caddyfile`) | TLS on 80/443 (and HTTP/3 on udp/443), `/rtc*` → LiveKit, everything else → ring-server, `/internal/*` blocked; admin API only on `/var/lib/caddy/admin.sock` (caddy user) |
| `ring-server.service` | 127.0.0.1:8765, `/etc/ring/server.env` | Control plane; SQLite at `/var/lib/ring/ring.sqlite3` |
| `ring-media.service` | no listener, `/etc/ring/media.env` | Representatives, recorder, voicemail, Deepgram STT; working files in `/var/lib/ring/media` |
| `livekit.service` | 127.0.0.1:7880, `/etc/livekit/livekit.yaml` (`deploy/livekit.yaml.tmpl`) | ICE 7881/tcp and 7882–7892/udp, TURN 3478/udp |
| `ring-backup.timer` | daily 03:30 UTC | SQLite online backup to `s3://…/backups/` |

Host layout:

```
/opt/ring/releases/<id>/{bin,deploy,RELEASE.json}       one directory per release
/opt/ring/current, /opt/ring/previous                   symlinks the units run from
/opt/ring/tools/{caddy-2.11.7,livekit-1.13.10}/         pinned upstream binaries (sha256-checked)
/etc/ring/{server,media}.env                            0600 root, rendered from the secret
/var/lib/ring                                           state (owned by ring, 0700)
/var/backups/ring                                       pre-deploy snapshots and local backups
```

The S3 bucket holds `releases/` (release archives and the installer), `backups/`, and the
application's objects under `production/`:

| Prefix | What | Kept |
|---|---|---|
| `calls/` | Recordings, Opus in MP4 | S3 Standard for one to two days, then Glacier Deep Archive, for good |
| `voicemail/` | Voicemail, Opus in MP4 | S3 Standard, until deleted |
| `playback/` | WAVs made for apps that can't play Opus | a day; made again when asked for |
| `recordings/` | WAVs from releases up to 1.2.0 | until 7 days after they are compressed into `calls/` |

## Tools you need

- AWS CLI v2 with credentials for the account, region `us-west-1`.
- Python 3.9 or newer.
- For builds: Rust 1.98, colima (an arm64 docker host), and `cargo-zigbuild` and `cargo-xwin` for
  the CLI.
- For platform steps: `silicon-apps`, `silicon-accounts` and `ting`, signed in as si:tos.

## Build a release

```sh
colima start                          # if it is not running
scripts/build-linux-server.sh         # ring-server + ring-media for aarch64 AL2023 → dist/server/
deploy/deploy.py package              # → dist/release/<id>.tar.gz and <id>.json
```

On a slow or flaky network, the container's libwebrtc download can time out. Fetch
`webrtc-linux-arm64-release.zip` (the URL is in the error) on the host, unzip it under `target/`,
and run `LK_CUSTOM_WEBRTC=target/…/linux-arm64-release scripts/build-linux-server.sh`.

The server binaries can also come from the **Server binaries** workflow
(`.github/workflows/media.yml`): download its `ring-server-linux-aarch64` artifact into
`dist/server/`.

A release id is `<version>-<git sha>-<content hash>`, so rebuilding the same tree produces the same
id. `deploy.py package` warns when shipped paths have uncommitted changes.

## Deploy

```sh
deploy/deploy.py release --dry-run    # package and resolve the target; uploads nothing
deploy/deploy.py release              # upload, install over SSM, print the result
```

`release` uploads the archive to `s3://silicon-ring-assets-smdjuu0paizr/releases/<id>.tar.gz`
(skipped when the same bytes are already there), stages `deploy/install-release.sh` next to it, and
runs it as root through `AWS-RunShellScript` on the instance named by the stack's `InstanceId`
output. On the host the installer:

1. takes the deploy lock (`flock /run/ring-deploy.lock`);
2. downloads the archive and checks its SHA-256, then extracts it into `/opt/ring/releases/<id>`
   (refusing links, absolute paths and unexpected top-level entries);
3. installs the pinned Caddy and LiveKit binaries once, each checked against its SHA-256;
4. renders `/etc/ring/server.env`, `/etc/ring/media.env` and `/etc/livekit/livekit.yaml` from the
   secret (key names are printed, values never), and installs the Caddyfile and units;
5. validates the Caddyfile, snapshots the SQLite database to `/var/backups/ring/pre-<id>-<time>`,
   and switches `/opt/ring/current` atomically;
6. restarts in dependency order: LiveKit (only when its binary or configuration changed, because a
   restart drops calls in progress), ring-server (until `/healthz` answers), ring-media (until it
   stays up without restarting), then Caddy (reloaded when only the Caddyfile changed);
7. checks `/healthz` and `/v1/meta` on `https://backend.ring.teamofsilicons.com` against 127.0.0.1. A fresh host gets its certificates here, which can take a minute.

If any step fails, the installer puts back the previous release, configuration and database
snapshot, restarts the services and exits non-zero; `deploy.py` prints the host's output and exits 1.
It keeps the last five releases and ten snapshots.

## Roll back

```sh
deploy/deploy.py rollback                    # to /opt/ring/previous
deploy/deploy.py rollback --to <release id>  # to any release still on the host
deploy/deploy.py rollback --restore-db       # also restore the snapshot taken before the current release
```

A rollback renders the configuration from the secret as it is now. Releases up to 1.3.0 read other
setting names (`RING_PUBLIC_URL`, `RING_WEB_URL` and others) and served the web app from the host, so
going back to one also needs the secret's version from before the change, and `ring.` pointing at the
host again.

Without `--restore-db` the database stays as it is, which is right unless the release being rolled
back changed the schema in a way the older one cannot read. Pre-deploy snapshots older than 35 days
are deleted by the daily backup (see Backups), so `--restore-db` needs a release installed less
than 35 days ago.

## Status and logs

```sh
deploy/deploy.py status                                   # releases, units, health checks
deploy/deploy.py logs --unit ring-server --lines 300
deploy/deploy.py logs --unit ring-media --since '1 hour ago'
deploy/deploy.py logs --unit livekit
deploy/deploy.py logs --unit caddy
```

For an interactive shell, use Session Manager (needs the `session-manager-plugin`):

```sh
aws ssm start-session --region us-west-1 --target "$(aws cloudformation describe-stacks --region us-west-1 \
  --stack-name silicon-ring --query "Stacks[0].Outputs[?OutputKey=='InstanceId'].OutputValue" --output text)"
sudo journalctl -u ring-server -f
```

`RUST_LOG` in the secret sets the log filter for both Rust services (default `info`).

## Video

Cameras go through LiveKit like microphones, between the carbons on a call. Nothing stores them.
ring-media receives a camera only while a silicon is on the call, and only from a device whose app
said it tells its user (`X-Ring-Supports: silicon_video`). It puts those cameras into one picture,
twice a second, and sends that to GPT-Live over WebRTC.

- GPT-Live takes video from `gpt-live-1.2` on. `/v1/meta` lists `silicon_video` when ring-media can
  show it video: the model takes it, and libwebrtc can encode H.264 on the host.
- If WebRTC to OpenAI fails, the silicon still talks, over a WebSocket, and says it can't see. The
  log then has `no video connection to GPT-Live, using sound only`.
- To stop silicons seeing without a new build, set `RING_GPT_LIVE_MODEL=gpt-live-1.1` in the runtime
  secret and deploy. Apps then say that silicons don't see video.
- OpenAI charges $0.07 a minute for a silicon while it is shown video, and $0.05 otherwise.

- LiveKit accepts VP8 and H.264 (`enabled_codecs` in `deploy/livekit.yaml.tmpl`). Changing that
  file restarts LiveKit on deploy, which drops calls in progress: check for active calls first.
- Traffic is the cost. A camera is up to about 2 Mbit/s in, and about 1.7 Mbit/s out to each
  viewer, so an hour of video between two people is roughly 1.5 GB of AWS egress (audio alone is
  under 0.1 GB). The CPU cost on the host is small, because LiveKit forwards video and does not
  re-encode it.
- To turn video off everywhere, remove the video codecs from `enabled_codecs` and deploy. Apps
  then keep the audio and report that the camera could not start.

## Interface webhooks

A Silicon Interface can register a webhook as the push of its device (`docs/interface.md`).
ring-server sends to it directly from the host: https only, public addresses only, no redirects,
10 seconds at most. Failures are logged by ring-server without the URL's query or any payload.
`RING_WEBHOOK_ALLOW_PRIVATE=1` lets a development server send to http and private addresses. Never
set it in production: it would let any account make the host call its own network.

## Backups and restore

- `ring-backup.timer` copies every SQLite database with SQLite's online backup, checks the copy's
  integrity, and uploads `backups/scheduled-<host>-<UTC>.tar.gz` (SSE-S3). The host keeps the last
  seven archives too.
- Backups are kept for 35 days, so a deleted Ring account is gone from every copy within 35 days:
  - S3: the bucket's lifecycle rule `expire-database-backups` (`deploy/stack.yaml`) expires
    objects under `backups/` 35 days after upload. It matches that prefix only, never
    `production/` or `releases/`. It takes effect once the stack change is applied
    (`deploy/deploy.py stack`, then `--execute`); check it with
    `aws s3api get-bucket-lifecycle-configuration --bucket silicon-ring-assets-smdjuu0paizr`.
  - On the host: each backup run deletes archives and `pre-*` snapshots in `/var/backups/ring`
    older than 35 days. `backup.py` refuses a `--prefix` outside `backups/`.
- `deploy/deploy.py backup --label <label>` does the same on demand. It works on any host with
  Python 3 and the AWS CLI, including pre-1.0 hosts.
- To restore onto a host, for example after the instance was replaced:
  `deploy/deploy.py release --restore-backup s3://silicon-ring-assets-smdjuu0paizr/backups/<file>.tar.gz`.
  The database that was there is snapshotted first and put back if the release fails.

Recordings and voicemail audio live in S3 and are not part of these backups.

## Recordings and the archive

Two lifecycle rules in `deploy/stack.yaml` do the moving: `archive-recordings` (`production/calls/` to
`DEEP_ARCHIVE` after a day, never expired) and `expire-playback-copies` (`production/playback/`, a day).
The instance role may restore (`s3:RestoreObject`) under `production/calls/` only. **Apply the stack
before or right after the release that writes `calls/`** (`deploy/deploy.py stack`, look at the change
set, then `--execute`): without the rules recordings stay in S3 Standard, and without the permission
getting one back answers `503`. Neither loses anything.

- **Order.** ring-server and ring-media ship in one release. If they differ for a while, ring-server
  asks for WAVs until ring-media says it can compress, so nothing is lost either way.
- **Old recordings.** After 1.3.0 (live 2026-12-25) ring-server compresses the WAVs under `recordings/`, one at a
  time and only while no call is live. A WAV is deleted, **for good**, 7 days after its compressed copy
  was checked and took its place. What is left:
  `SELECT COUNT(*) FROM calls WHERE recording_key LIKE '%.wav';`
- **Undoing a bad compression** within those 7 days. Release the fix first: ring-server compresses any
  WAV a call points at again, within the hour. Then, for each call, take the WAV off the deletion queue
  and point the call back at it:
  `DELETE FROM pending_files WHERE key = 'production/recordings/<ringid>.wav';`
  `UPDATE calls SET recording_key = 'production/recordings/<ringid>.wav' WHERE ringid = '<ringid>';`
  Rolling back to 1.2.0 does not stop the queue: run the first statement for every WAV you want to keep.
- **Rolling back** to 1.2.0 still plays WAVs and `.m4a` files that aren't archived, but that
  release can't restore archived ones.
- **Restores.** `SELECT ringid, requested_at FROM recording_restores;` lists what is on its way. A
  restore takes up to 12 hours, and ring-server looks every 10 minutes.
- **Deep Archive bills each file for at least 180 days**, also when its call is deleted sooner. At these
  sizes that is a fraction of a cent.

Prices in us-west-1 (December 2026), and what an hour of recorded call costs:

| | Before | Now |
|---|---|---|
| Size | 346 MB | about 7 MB (up to 11) |
| Storage a month | $0.026 per GB: $0.0090 | $0.002 per GB: $0.00002 |
| Getting it back once | — | $0.022 per GB and $0.0001 a request: about $0.0003 |

Two larger costs of the same hour, for two people taking turns (`udd/architecture.md`, "Speed, load and
cost"): traffic to Deepgram, at $0.09 per GB, goes from about $0.06 to $0.002, and the audio Deepgram
processes falls to about a third. Check that second one on Deepgram's usage page after the release: Ring
assumes that a connection kept open without audio is free. ring-media logs `heard_s` and `sent_s` for each
person when their transcription ends.

## Account deletion

`DELETE /v1/me` and Accounts' `account.deleted` delete an account's Ring data (`udd/api.md`). A
deletion is queued in `pending_deletions` and S3 audio to delete in `pending_files`; ring-server
retries both at startup and every minute, backing off to once an hour, until they complete. To see
what is waiting (on the host, as root):

```sh
sqlite3 /var/lib/ring/ring.sqlite3 "SELECT account_uuid, initiator, attempts, last_error FROM pending_deletions;
  SELECT COUNT(*), MAX(attempts) FROM pending_files;"
```

A row that keeps failing logs `Ring account deletion failed` or `could not delete stored audio` in
`deploy.py logs --unit ring-server`. While a deletion is pending that account cannot sign in.
ring-media drops a deleted account's cached greetings (`/var/lib/ring/media/greetings`) when told,
and deletes any cached greeting unused for 30 days.

## The runtime secret

`deploy/secrets.py` rebuilds `silicon-ring/production` from local files every time, so any key the
1.0 services do not read (IAM, Honeycomb, telemetry, organisations, test realms) disappears.
`deploy/render-config.py` refuses to deploy while such a key is still in the secret.

```sh
deploy/secrets.py                     # plan: key names, sources, and added/changed/removed keys
deploy/secrets.py --apply             # write it
```

| Key | Source |
|---|---|
| `SILICON_RING_BACKEND_URL`, `SILICON_RING_URL` | fixed: `https://backend.ring.teamofsilicons.com`, `https://ring.teamofsilicons.com` |
| `RING_LIVEKIT_URL` | fixed: `http://127.0.0.1:7880`. Clients connect to it through `SILICON_RING_BACKEND_URL` |
| `RING_ACCOUNTS_APP_ID` | fixed: `ring`. Accounts and Ting are at their defaults (`crates/ring-proto/src/endpoints.rs`); `SILICON_ACCOUNTS_BACKEND_URL` and `SILICON_TING_BACKEND_URL` change them |
| `RING_S3_BUCKET`, `RING_S3_PREFIX`, `AWS_REGION` | fixed: `silicon-ring-assets-smdjuu0paizr`, `production/`, `us-west-1` |
| `RUST_LOG` | fixed: `info` |
| `RING_LIVEKIT_API_KEY`, `RING_LIVEKIT_API_SECRET`, `RING_MEDIA_SECRET`, `RING_ENCRYPTION_KEY` | generated on the first 1.0 write, then kept |
| `RING_ACCOUNTS_APP_SECRET` | `secrets/platform/ring-app.private.json` (`app_secret`) |
| `RING_ACCOUNTS_WEBHOOK_SECRET` | the `whsec_…` value in `secrets/platform/accounts-webhook.private.json` (saved `silicon-apps webhook ring set\|rotate --json` output); kept from the current secret when that file is absent |
| `OPENAI_API_KEY`, `DEEPGRAM_API_KEY`, `RING_APNS_KEY_ID`, `RING_APNS_TEAM_ID`, `RING_APNS_BUNDLE_ID` | `secrets/dev.env` |
| `RING_DELEGATION_MODEL` (optional) | `secrets/dev.env`. Unset, representatives delegate to `gpt-6.1-terra`; `client` sends every delegation straight to the silicon, the quick fallback if delegation to the model fails (ring-media logs `the delegation backend failed` or `responses_validation_failed`) |
| `RING_GPT_LIVE_MODEL` (optional) | `secrets/dev.env`. Unset, every GPT-Live session uses `gpt-live-1.2`, which sees video ($0.05 a minute, $0.07 while someone shows video). `gpt-live-1.1` goes back to the previous model without a new build: silicons then only hear, and the apps say so |
| `RING_APNS_KEY_BASE64` | `secrets/AuthKey_<key id>.p8` |
| `RING_FCM_SERVICE_ACCOUNT_BASE64` | `secrets/firebase-service-account.json` |
| `RING_VAPID_PRIVATE_KEY`, `RING_VAPID_PUBLIC_KEY` | `secrets/vapid/{private,public}.b64url` |

The host adds `RING_BIND=127.0.0.1:8765`, `RING_DATA_DIR=/var/lib/ring`,
`RING_MEDIA_DATA_DIR=/var/lib/ring/media` and `RING_MEDIA_SERVER_URL=ws://127.0.0.1:8765/internal/media`
itself, because the units and the Caddyfile depend on them.

A secret change reaches the host on the next install. To apply one without new code, run
`deploy/deploy.py release` again: the same tree gives the same release id, and the installer
re-renders the configuration and restarts what changed.

### Rotating secrets

| Secret | How | Effect |
|---|---|---|
| LiveKit key pair | `deploy/secrets.py --rotate RING_LIVEKIT_API_KEY --rotate RING_LIVEKIT_API_SECRET --apply`, then deploy | LiveKit restarts: calls in progress drop. Deploy when no call is active. |
| Media secret | `--rotate RING_MEDIA_SECRET --apply`, then deploy | ring-server and ring-media restart together; active representatives restart. |
| Encryption key | `--rotate RING_ENCRYPTION_KEY --apply`, then deploy | Every sealed Accounts refresh token becomes unreadable: everyone is signed out. Only after a leak. |
| Accounts app secret | `silicon-apps authors ring rotate-secret --json`, save `app_secret` into `secrets/platform/ring-app.private.json` (0600), `deploy/secrets.py --apply`, deploy | The old secret stops at once, so sign-ins fail until the deploy finishes. |
| Accounts webhook secret | `silicon-apps webhook ring rotate --json > secrets/platform/accounts-webhook.private.json` (with `umask 077`), `deploy/secrets.py --apply`, deploy | Deliveries fail until the deploy; replay them afterwards (below). |
| APNs, FCM, VAPID, OpenAI, Deepgram | replace the file or the value in `secrets/`, `deploy/secrets.py --apply`, deploy | A new VAPID pair invalidates every browser's Web Push subscription until the web app re-subscribes. |

## Silicon Accounts webhook

Ring keeps names, photos and ids current, and ends sessions, from the Accounts webhook at
`https://backend.ring.teamofsilicons.com/v1/accounts/webhook` (HMAC-signed; ring-server verifies it
with `RING_ACCOUNTS_WEBHOOK_SECRET`).

```sh
umask 077
silicon-apps webhook ring set https://backend.ring.teamofsilicons.com/v1/accounts/webhook \
  --idempotency-key "$(cat secrets/platform/webhook-set-key.txt 2>/dev/null || uuidgen | tee secrets/platform/webhook-set-key.txt)" \
  --json > secrets/platform/accounts-webhook.private.json   # the whsec_ secret is shown once
deploy/secrets.py --apply && deploy/deploy.py release
silicon-apps webhook ring show --json
silicon-accounts app --app-id ring webhook test                         # needs the app secret (app use ring --secret-stdin)
silicon-accounts app --app-id ring webhook deliveries --status failed
silicon-accounts app --app-id ring webhook replay …                    # after an outage or a rotation
```

The default events are what Ring needs: `id_change`, `display_name_change`, `pfp_change`,
`access_removed` (sign-outs and removed access) and `account_deleted`.

The sign-in setup (methods, redirect URIs, branding) is in `secrets/platform/signin-patch.json`; its
redirect URIs are listed in [`udd/accounts.md`](../udd/accounts.md).

## Ting notification types

ring-server notifies silicons through Ting with 13 types, listed with their descriptions and the
JSON Schema of their `data` in `deploy/ting-types.json` (`ring::ting::types` in the server; a test
keeps the two in step). Since Ting 0.4.0 a type is exactly `ring.<letters and digits>`
(`ring.callIncoming`); Ting refuses the three-part names Ring used before (`ring.call.incoming`),
which stay in its catalog as history. Type names are permanent; descriptions and schemas change.

The script needs the Ting 0.4.0 CLI. If the installed `ting` is older, build it from
`silicon-ting` (`cargo build --release -p silicon-ting-cli`) and point `TING` at it.

```sh
silicon-accounts login --app ting -q | ting login --token-stdin   # once, as si:tos
deploy/ting-types.py                     # plan: register / update / unchanged / legacy
deploy/ting-types.py --apply             # register new types, refresh descriptions and schemas
deploy/ting-types.py --apply --retire    # also re-describe two-part types Ring no longer sends
```

A send to an unregistered type fails, so register a new type before deploying the server that
sends it.

## The ring CLI on Silicon Apps and GitHub

Silicon Apps is for silicons: its packages are the `ring` CLI only. Where Ring has a desktop app, a
package's install script also adds it for the people on that machine, per user
(`scripts/apps-install/`: `linux.sh` extracts the AppImage, `windows.cmd`/`windows.ps1` the
self-contained build, `macos.sh` the notarized Ring.app). They never fail the CLI install, skip
headless machines, give way to Ring installed for everyone, and `RING_NO_DESKTOP=1` turns them off.

```sh
scripts/build-cli.sh TARGET...       # one run builds every target to package (it clears other archives)
gh workflow run cli-windows.yml      # ring.exe built and checked on Windows; zip its artifact into dist/cli
scripts/package-apps.py              # six Apps targets → dist/apps/ (validate + pack, local; the desktop
                                     # builds come from dist/desktop: the GitHub release's assets + SHA256SUMS)
scripts/publish-apps.py plan         # the exact command sequence; changes nothing
scripts/publish-apps.py preflight    # read-only: signed in as si:tos, Linux runners live, app exists
scripts/publish-apps.py all          # upload → release → promote → readiness → publish → verify
gh workflow run apps-install.yml -f spec='ring>dev' -f version=X.Y.Z   # install check on Windows and Linux;
                                     # X.Y.Z is the CLI version (`ring --version`), not the Apps release
```

The CLI has its own version (`crates/ring-cli/Cargo.toml`). Linux packages are checked by Apps'
runners. Windows and macOS have none: Apps takes the uploader's word (`--confirm-platform-checks`),
so `publish-apps.py` uploads them only with evidence: `package-apps.py` runs the three commands on an
Apple silicon Mac for macos-aarch64, and Windows needs `--confirmed windows-x86_64=<binary sha256>`
after running that exact `ring.exe` on Windows: `.github/workflows/cli-windows.yml` builds it on
Windows, runs the three commands signed out and prints its SHA-256 (its header has the steps), and
the apps-install check later runs the installed one. Every release must include linux-x86_64,
windows-x86_64 and macos-aarch64.

Each mutation keeps its idempotency key, request and result under
`secrets/platform/apps-<version>-<step>-*`, so a step that ended uncertainly is retried with the
same key, and a finished step is never repeated. Versions are immutable on Apps, and development and
production versions are separate: production 1.0.1 was promoted from development 1.0.2, after the
apps-install check found a Windows path bug in development 1.0.1, and production 1.0.2 (from
development 1.0.3) only swapped in the build 10 Mac app, and production 1.0.3 (from development 1.0.4,
2026-11-24) repacked linux-x86_64, linux-aarch64, windows-x86_64 and macos-aarch64 with the 1.0.1
desktop apps (recording notice); each of those carries the ring 1.0.1 CLI. Production 1.0.4 (from
development 1.0.5, 2026-12-07) carries the ring 1.0.2 CLI, whose help and `ring docs` name the Ting
0.4.0 types, with the same desktop apps. Development and production 1.1.0 (2026-12-25) carry the ring
1.1.0 CLI and the 1.1.0 desktop apps (video calls, moving calls), 1.2.0 the ring 1.2.0 CLI and
desktop apps (silicons see video), and 1.3.0 the ring 1.3.0 CLI and desktop apps (the archive). To change one target, release the other targets'
production package ids again with the new package.

Release the development channel first, run the apps-install check against `ring>dev`, then promote.

Intel Macs and Windows on ARM install from GitHub Releases (`install.sh` on the web app fetches the
archive and checks it against `SHA256SUMS`). Pushing a tag `v<workspace version>` runs
`.github/workflows/release.yml`, which builds the CLI for six targets, the Linux app and the Windows
app, and creates a **draft** release with every asset and `SHA256SUMS`. Review the draft, then
publish it on GitHub.

The website and README link asset names that carry the version (`Ring-macOS-1.3.0.dmg`,
`Ring-android-1.3.0.apk`) on the latest release, and `scripts/package-apps.py` looks for
`Ring-<workspace version>-<arch>.AppImage`. So a release that changes the workspace version goes out in
this order: add the Mac dmg and zip and the Android apk to the draft, rebuild `SHA256SUMS`, publish the
draft, then deploy the web build whose links name the new files (`web/components/ring/get-apps.tsx`).
Before 1.1.0, newer builds (the 1.0.1 apps) replaced the v1.0.0 release's assets under
their 1.0.0 names instead; since 1.1.0 every release has a tag of its own.

## Changing the stack

```sh
deploy/deploy.py stack                     # create a change set from deploy/stack.yaml and print it
deploy/deploy.py stack --execute           # apply it
deploy/deploy.py stack --new-ami --execute # move the host to the latest AL2023 arm64 image
```

`deploy.py stack` pins the image the running instance came from (`PinnedAmi`), so an update that
only touches, say, the security group never replaces the host. It keeps the host's size too, unless
`--instance-type` names another, which restarts the host. Read the change set before
executing: `Replacement=True` on `Instance` means a new host and an empty `/var/lib/ring`. In that
case run `deploy/deploy.py backup` first, then after the update, once the instance shows up in
`aws ssm describe-instance-information`, run `deploy/deploy.py release --restore-backup s3://…`.

The bucket and the Elastic IP are kept across replacement (`DeletionPolicy: Retain` on the bucket;
the EIP association moves to the new instance), so DNS (Namecheap: `backend.ring.` → 13.57.4.48)
never changes.

## Moving to 1.0 (one time)

The pre-1.0 host is an x86_64 t3.small with a different secret and layout. In order:

1. `silicon-apps webhook ring set …` (above) so `accounts-webhook.private.json` exists.
2. `deploy/secrets.py`, review, `deploy/secrets.py --apply`. This removes every pre-1.0 key.
3. `deploy/deploy.py backup --label pre-1-0` (the old database does not fit the 1.0 schema; the
   backup is for the record).
4. `deploy/deploy.py stack`, check that `Instance` is replaced and `Assets`/`Address` are not, then
   `--execute`.
5. Wait for SSM, then `deploy/deploy.py release` with a fresh `dist/server`.
6. `deploy/ting-types.py --apply --retire`.
7. Smoke test:
   ```sh
   curl -fsS https://backend.ring.teamofsilicons.com/healthz
   curl -fsS https://backend.ring.teamofsilicons.com/v1/meta
   silicon-accounts login --app ring -q | ring login --slt-stdin
   ring login status --json && ring call init c:<you> --start "Hello from Ring 1.0."
   ```
8. `scripts/publish-apps.py all`, then tag `v1.0.0` for the GitHub release.

## Troubleshooting

| Symptom | Look at |
|---|---|
| `deploy.py release` says another deploy is running | a previous SSM command still holds `/run/ring-deploy.lock`; check `aws ssm list-commands` |
| Install fails at "https gateway" on a new host | `deploy.py logs --unit caddy`: ports 80/443 reachable, DNS pointing at 13.57.4.48, ACME rate limits |
| Calls connect but there is no audio | security group ports 7881/tcp, 7882–7892/udp, 3478/udp; `deploy.py logs --unit livekit` should show 13.57.4.48 as the external or node IP (`found external IP via STUN`, then `using external IPs` or `using node IP for NAT1To1Ips`). If it shows anything else, replace `use_external_ip: true` with `node_ip: 13.57.4.48` in `deploy/livekit.yaml.tmpl` and deploy |
| `ring-media` restarts in a loop | `deploy.py logs --unit ring-media`; it needs ring-server's `/internal/media` and LiveKit on 7880 |
| Silicons get no call notifications | `ring notifications status` on the silicon; `deploy/ting-types.py` shows unregistered types; `deploy.py logs --unit ring-server` for Ting errors |
| Names or photos are stale, or sign-outs do not apply | `silicon-accounts app --app-id ring webhook deliveries --status failed` |
| Someone cannot sign in: "Your Ring account is still being deleted." | `pending_deletions` (see Account deletion) and the `Ring account deletion failed` log lines |
