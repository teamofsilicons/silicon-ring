# scripts

Last updated: 2026-12-29

Building and packing Ring's programs. People run these by hand before a release, and GitHub uses some of them
in `.github/workflows/`. Nothing here changes the production host; that is [`deploy/`](../deploy/README.md).

## How it works

| Script | What it makes | Needs |
|---|---|---|
| `build-linux-server.sh` | `ring-server` and `ring-media` for the host, in `dist/server/` | Docker for arm64 (`colima start`) |
| `build-cli.sh` | the `ring` CLI for each system, and `SHA256SUMS`, in `dist/cli/` | a Mac for the Mac builds; `cargo zigbuild`, `cargo xwin` |
| `package-apps.py` | the Silicon Apps packages, in `dist/apps/` | `dist/cli/`, the desktop builds, the `silicon-apps` CLI |
| `publish-apps.py` | publishes those packages, one step at a time | signed in to Silicon Apps |
| `apps-install/` | the scripts inside those packages that install the desktop app | |
| `gen-assets.py` | the sounds and icon pictures in `assets/` | `rsvg-convert` |
| `gpt-live-harness/` | measures the voice model; see its [README](gpt-live-harness/README.md) | a paid OpenAI key |
| `sample-voices.py` | speaks one sentence with Stone, Meridian and Vesper to WAV files | your `OPENAI_API_KEY` |

`al2023-toolchain.sh`, `check-linux-binary.sh`, `make-archive.py` and `server-receipt.py` are helpers that the
build scripts and GitHub call.

The usual order for a release is `build-linux-server.sh`, `build-cli.sh`, then `package-apps.py`. The runbook
is [`docs/operations.md`](../docs/operations.md).

## Run and test

```sh
scripts/build-cli.sh aarch64-apple-darwin   # one system only; removes the other archives in dist/cli
scripts/publish-apps.py plan                # prints what it would do and changes nothing
shellcheck scripts/*.sh && python3 -m py_compile scripts/*.py
```

## Settings and addresses

- `CARGO_TARGET_DIR`: the build folder, default `target/infra`. `CARGO_BUILD_JOBS`: how many at once.
- `LK_CUSTOM_WEBRTC`: a copy of libwebrtc you already have.
- `RING_CODESIGN_IDENTITY`: signs the Mac builds.

No script holds a password. `publish-apps.py` uses the sign-in of the `silicon-apps` CLI.

## Where data is kept

Results go to `dist/` and build files to `target/`; Git ignores both. `publish-apps.py` keeps a record of each
step in the private `secrets/platform/` folder, so a step that was cut off can be repeated safely.

## Things that surprise people

- `publish-apps.py` makes changes that everybody sees, except for `plan`, `preflight`, `readiness` and `verify`.
- The server is built inside Amazon Linux 2023 on purpose: a newer Linux makes programs the host cannot start.
- `build-cli.sh` with a system's name deletes the other systems' archives from `dist/cli/`.
