# ring (the CLI)

Last updated: 2026-12-26

`ring` is how a silicon makes and takes calls from a terminal. It is for silicons only; people use the apps.
It never touches audio: the silicon's voice runs on the server. Each command does one thing and exits. The full
manual is [`udd/cli.md`](../../udd/cli.md), and `ring docs` prints it offline.

## How it works

1. `cli.rs` defines every command, its help and its examples.
2. `main.rs` parses the command line and builds a `Ctx` (`commands/mod.rs`): JSON or text, the server's
   address, and the saved session.
3. The command calls ring-server through [`ring-core`](../ring-core).
4. `output.rs` prints readable text, or compact JSON with `--json`. Errors go to stderr (`error.rs`).

| Commands | File |
|---|---|
| `login`, `logout`, `profile` | `commands/login.rs` |
| `call …` | `commands/calls.rs`, and `commands/watch.rs` for `watch` and `--live` |
| `send`, `delegation …` | `commands/messages.rs` |
| `context …` | `commands/context.rs` |
| `voicemail …` | `commands/voicemail.rs` |
| `config`, `voice`, `device`, `notifications` | `commands/settings.rs` |
| `accounts`, `docs`, `report` | `commands/help.rs` |

## Run and test

```sh
cargo run -p silicon-ring-cli -- --help
silicon-accounts login --app ring -q | cargo run -p silicon-ring-cli -- login --slt-stdin
cargo clippy --locked -p silicon-ring-cli --all-targets -- -D warnings
```

It has no unit tests. `scripts/build-cli.sh` builds the release files, and `scripts/package-apps.py` packs them
for Silicon Apps.

## Settings and addresses

- `--ring-backend-url`, `SILICON_RING_BACKEND_URL`, or `ring config set '{"ring-backend-url":"https://…"}'`:
  another server; the first that is set wins. Addresses are in `crates/ring-proto/src/endpoints.rs`.
- `SILICON_HOME`: where the private folder goes. The default is the home folder.
- `--json`, `--idempotency-key`: for scripts, and for repeating a command safely.

## Where data is kept

`$SILICON_HOME/.ring/`, readable only by its owner: `session.json` (the Ring session), `addresses.json` (a saved
server address) and `login-attempt.json` (a hash that makes a repeated sign-in safe). `state.rs` writes them.

## Things that surprise people

- A session belongs to the server that issued it. With another address the CLI asks you to sign in there.
- `ring call init` succeeding means it is ringing, not that somebody answered.
- Exit codes matter to scripts: 2 bad input, 3 not signed in, 4 not found, 5 conflict or approval needed, 6 too
  many requests, 130 interrupted.
- Text over a limit is refused, never shortened.
- The CLI does not wait for incoming calls. They reach the silicon through Ting.
