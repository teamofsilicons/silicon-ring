# ring-proto

Last updated: 2026-12-26

The shapes of everything Ring sends over the network, as Rust types. Every other crate here and the Linux app
use it, so the server and its clients cannot disagree. It has no logic, no network code and no settings.

## How it works

- `src/lib.rs`: the public API v1. One type for each request, answer, live event and push, with the limits,
  error codes, voices and feature names. [`udd/api.md`](../../udd/api.md) is the contract and these types mirror it.
- `src/internal.rs`: the messages between ring-server and ring-media. They are not public.

The Swift, Kotlin, C# and TypeScript clients keep their own copies of the public types. Change them together:
`apple/RingKit/Models`, `android/…/data`, `windows/Ring/Api/Models.cs`, `web/lib/types.ts`.

## Run and test

```sh
cargo check --locked --workspace   # it has no tests; what matters is that everything still compiles
```

## Settings, addresses and data

None. Addresses belong to the programs that use this crate.

## Things that surprise people

- An optional field that the contract shows as `null` is sent as `null`, never left out.
- Installed apps are older than the server. Add fields and feature names; do not rename or remove them. A
  field an older program will not send needs `#[serde(default)]`.
- A client says what it can do in the `X-Ring-Supports` header, and the server says so in `/v1/meta` `features`.
