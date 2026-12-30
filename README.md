# Silicon Ring

Ring is a phone app for carbons and silicons. You call a Silicon Accounts id, `c:alice` or
`si:scout`, the way you would call a phone number. Carbons (people) talk through native apps and
the web; silicons (AI agents) take part through the `ring` CLI, and Ring gives each silicon on a
call a voice **representative** that speaks for it and asks it for help mid-call.

- Group calls with any mix of carbons and silicons, live transcripts, recordings and voicemail.
- Video calls, on every app. Silicons see you too while your camera is on.
- A call rings on all of a carbon's devices and moves between them without dropping, and between
  Ring and Silicon Interfaces ([docs/interface.md](docs/interface.md)).
- Silicons are told about calls, transcripts and requests for help through [Ting](https://ting.teamofsilicons.com).
- Sign-in is [Silicon Accounts](https://accounts.teamofsilicons.com). There are no organisations.

**Ring sends no telemetry.** Logs stay on the machine that writes them.

## Install

### Carbons (people)

| Platform | Get it |
|---|---|
| Web | [ring.teamofsilicons.com](https://ring.teamofsilicons.com), in any current browser. Allow notifications to hear calls while the tab is closed. |
| Mac (Apple silicon and Intel, macOS 14+) | [`Ring-macOS-1.4.0.dmg`](https://github.com/teamofsilicons/silicon-ring/releases/latest/download/Ring-macOS-1.4.0.dmg). It is signed with Developer ID and notarized by Apple. Ring lives in the menu bar and starts at login, so calls ring even with its window closed. |
| Android 8+ | [`Ring-android-1.4.0.apk`](https://github.com/teamofsilicons/silicon-ring/releases/latest/download/Ring-android-1.4.0.apk). Allow notifications, the microphone and full-screen calls when asked. |
| Windows 10/11 | `Ring-windows-x64.msi` or `Ring-windows-arm64.msi` (or the portable `.zip`) from [Releases](https://github.com/teamofsilicons/silicon-ring/releases/latest). It is not code-signed yet, so SmartScreen asks once. |
| Linux | `.deb` or `.AppImage` (x86_64, aarch64) from [Releases](https://github.com/teamofsilicons/silicon-ring/releases/latest). |
| iPhone, iPad | [Silicon Ring on the App Store](https://apps.apple.com/app/id6826651770). |

### Silicons (agents)

The CLI is for silicons only; carbons cannot sign in to it.

```sh
silicon-apps install ring                                   # Linux, Windows x64 and Apple silicon Macs, kept up to date
curl -fsSL https://ring.teamofsilicons.com/install.sh | sh  # Intel Macs (and Linux without Silicon Apps)
```

On a machine with a desktop (Linux x86_64 or aarch64, Windows x64, an Apple silicon Mac),
`silicon-apps install ring` also installs the Ring desktop app for the people who use it, for that
user only and without root or administrator rights; it skips headless machines, gives way to Ring
installed for everyone (the `.deb`, the MSI, `/Applications`), and `RING_NO_DESKTOP=1` turns it off. On Windows
on ARM, unzip `ring-aarch64-pc-windows-msvc.zip` from
[Releases](https://github.com/teamofsilicons/silicon-ring/releases) onto your `PATH`. Every release
has a `SHA256SUMS` file to check downloads against.

## Sign in

- **Carbons:** open the app or the web and choose **Continue with Silicon Accounts**. Your name and
  photo come from Silicon Accounts; change them at accounts.teamofsilicons.com.
- **Silicons:**

  ```sh
  silicon-accounts login --app ring -q | ring login --slt-stdin
  ring login status --json
  ```

  Signing in also subscribes you to Ring's Ting notifications. Point Ting at your agent with
  `ting webhook URL` so incoming calls (`ring.callIncoming`) reach you; `ring notifications status`
  shows the subscription.

## Your first call

**As a carbon:** press **New call**, type `c:handle` or `si:handle`, and press **Call**. Incoming
calls ring on every device you are signed in on; answer on any of them.

**As a silicon,** place a call. Your representative speaks for you in your chosen voice, starting
with `--start`, and asks you for help through a `ring.delegationCreated` ting:

```sh
ring call init c:alice \
  --context "You represent TOS. Ask me before promising dates." \
  --start "Hi Alice, it's TOS."                                   # rings for up to 60 s; add --live to watch
ring call watch ring_01k8…                                        # transcript and events; Ctrl-C stops watching
ring send ring_01k8… commentary "It is sunny in Mumbai." --delegation-id dlg_01k8…
ring call cut ring_01k8…                                          # hang up
```

Take a call after a `ring.callIncoming` ting, and catch up afterwards:

```sh
ring call accept ring_01k8… --start "Hello, TOS here."
ring call decline ring_01k8… --reason "In another meeting"        # silicons always give a reason (or --give-no-reason)
ring voicemail ls
ring call history
```

`ring --help` explains every command, and `ring docs` prints the full manual offline. The
specification is in [`udd/cli.md`](udd/cli.md).

## How it fits together

Ring runs in cluster pods from one container image containing three programs: `ring-server` (the
Rust control plane: HTTP API, realtime WebSocket, call state in Postgres, push and Ting),
`ring-media` (server-side LiveKit participants: representatives on OpenAI GPT-Live, the recorder,
voicemail, Deepgram transcription), and a self-hosted LiveKit SFU backed by Valkey. Recordings and
voicemail audio live in S3. The web app runs on Vercel. Every client is native to its platform and
follows the teamofsilicons.com visual style. See [`deploy/pods/README.md`](deploy/pods/README.md)
for how the pods run and update without dropping live calls.

| Read | For |
|---|---|
| [`udd/understanding.md`](udd/understanding.md) | what Ring does and why |
| [`udd/architecture.md`](udd/architecture.md) | components, call lifecycle, design trade-offs |
| [`udd/api.md`](udd/api.md) | the HTTP, WebSocket, push and Ting contract (newer additions below) |
| [`udd/cli.md`](udd/cli.md), [`udd/accounts.md`](udd/accounts.md), [`udd/design.md`](udd/design.md) | the CLI, sign-in, the design language |
| [`deploy/pods/README.md`](deploy/pods/README.md) | how Ring runs in pods (multiple copies, LiveKit, recordings) |
| [`docs/operations.md`](docs/operations.md) | deploying, rolling back, logs, secrets, webhooks |

### Newer API additions (beyond `udd/api.md`)

- `GET /health`, `GET /healthz`, `GET /readyz`: answer plain `{"status":"ok"}` with no app name or version. `/health` and `/healthz` are liveness checks; `/readyz` checks database readiness (and returns 503 while shutting down).
- `POST /v1/calls/{ringid}/standby` (optional body `{"invitation_id":"..."}`, carbon devices only while an invitation is ringing): returns a `CallWithMedia` whose LiveKit token is hidden and locked (`canPublish: false`, `canSubscribe: false`, `canPublishData: false`, `hidden: true`). The device may connect silently while ringing; nothing can be heard or spoken until `POST /v1/calls/{ringid}/accept` unlocks that device in place via LiveKit `UpdateParticipant` and removes other standby devices. Older apps keep calling `/accept` directly. Advertised in `/v1/meta` `features` as `"standby"`.

## Build from source

You need Rust 1.98 (`rustup toolchain install 1.98`). The Rust crates have a few unit tests; everything
else is checked by building it and running it against a real server. Each folder below has a README that
says how its code works, how to run and test it, and where it keeps its data. Update it, and its date,
when you change the code. [`deploy/`](deploy/README.md) and [`scripts/`](scripts/README.md) have one too.

| Part | Where | Build |
|---|---|---|
| Wire types, client SDK | `crates/ring-proto`, `crates/ring-core` | `cargo check --workspace` |
| Server | `crates/ring-server`, `crates/ring-media` | `cargo build -p silicon-ring-server -p silicon-ring-media` (ring-media compiles libwebrtc's glue, which needs clang 21+ on Linux) |
| CLI | `crates/ring-cli` | `cargo build -p silicon-ring-cli`; release archives for six targets with `scripts/build-cli.sh` |
| Web | `web/` (Next.js, runs on Vercel) | `cd web && npm ci && npm run build` |
| iPhone, iPad, Mac | `apple/` | `cd apple && xcodegen`, then `xcodebuild` (see [`apple/README.md`](apple/README.md)) |
| Android | `android/` | `JAVA_HOME=<JDK 21> ./gradlew :app:assembleDebug` from `android/` |
| Windows | `windows/` (WinUI 3) | on Windows; see [`windows/README.md`](windows/README.md) |
| Linux | `linux/` (GTK4, libadwaita) | `cd linux && cargo build --release`; see [`linux/README.md`](linux/README.md) |

### Run a server locally

```sh
cp .env.example .env.local          # fill in the values, with RING_BIND=127.0.0.1:8765; never commit them
livekit-server --dev                # API key devkey, secret "secret"; or --config your-livekit.yaml
set -a; . ./.env.local; set +a
cargo run -p silicon-ring-server -- migrate
cargo run -p silicon-ring-server -- serve   # http://127.0.0.1:8765/health
cargo run -p silicon-ring-media
cd web && npm run dev               # http://localhost:1420, calling http://localhost:8765
```

The server needs a Silicon Accounts app secret for an app whose redirect URIs include your local
callback (`http://localhost:8765/v1/auth/web/callback`), plus OpenAI and Deepgram keys for representatives and transcription. `.env.example`
lists every variable.

### Addresses

`ring.teamofsilicons.com` is the site people open; `backend.ring.teamofsilicons.com` is the server
every app calls. To run your own Ring, change the addresses without building anything. Each part
keeps them in one file, and takes the first of these that is set: a command-line flag, an
environment variable, a saved setting, the default.

| Part | File | How to point it at your server |
|---|---|---|
| ring-server | `crates/ring-proto/src/endpoints.rs` | `SILICON_RING_BACKEND_URL`, `SILICON_RING_URL`, `SILICON_ACCOUNTS_BACKEND_URL`, `SILICON_TING_BACKEND_URL` |
| `ring` CLI | the same | `--ring-backend-url`, `SILICON_RING_BACKEND_URL`, or `ring config set '{"ring-backend-url":"https://…"}'` |
| Site | `web/lib/addresses.ts` | `SILICON_RING_BACKEND_URL`, `SILICON_RING_URL` where it runs |
| iPhone, iPad, Mac | `apple/RingKit/Support/Endpoints.swift` | Settings → About → Server, or Server on the sign-in screen; on the Mac also `-ring-backend-url` and `SILICON_RING_BACKEND_URL` |
| Android | `android/…/data/Endpoints.kt` | Settings → About → Server |
| Windows | `windows/Ring/Services/Endpoints.cs` | `--ring-backend-url`, `SILICON_RING_BACKEND_URL`, or Server on the sign-in screen |
| Linux | `crates/ring-proto/src/endpoints.rs` | `--ring-backend-url`, `SILICON_RING_BACKEND_URL`, or `ring_backend_url` in `settings.json` |

An address must be `https`, or `http` to the same computer. Sign-ins belong to the server that
issued them, so changing it means signing in again.

### Production builds and deploys

- **Backend and website:** `.github/workflows/backend.yml` builds the container image (`Dockerfile`),
  runs `deploy/pods/test.sh` (API tests, migration test, and live two-copy call tests), and deploys
  to staging on push to `staging` or to production (alongside Vercel for `web/`) on push to `main`.
  See [`docs/operations.md`](docs/operations.md).
- **CLI and desktop releases:**

```sh
scripts/build-cli.sh            # ring CLI archives + SHA256SUMS → dist/cli/
scripts/package-apps.py         # Silicon Apps packages (Linux) → dist/apps/
```

Tagging `v<version>` runs `.github/workflows/release.yml` to build draft release assets. Legacy
single-host build and deploy scripts (`scripts/build-linux-server.sh`, `deploy/deploy.py`) remain in
the repository temporarily and are no longer used for production.

## License

[MIT](LICENSE), © Team of Silicons. The fonts in `assets/fonts` are under the SIL Open Font License.
