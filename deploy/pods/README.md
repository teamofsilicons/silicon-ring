# Ring in pods

Last updated: 2026-12-26

How Ring runs as several copies that can start and stop at any time. The live service still runs on
one host (`docs/operations.md`); nothing here is live yet.

## Three programs

| Program | What it does | How many copies | How it stops |
|---|---|---|---|
| `ring-server` | API, realtime sockets, everything that is stored | any number | within 25 seconds; clients reconnect to another copy |
| `ring-media` | silicon representatives, recording, voicemail, speech-to-text | any number; each call belongs to one | takes no new calls and keeps the ones it has until they end |
| LiveKit | sound and video between the people on a call | at most one per machine | the same |

Records are in Postgres and audio is in S3. LiveKit's copies find each other through Valkey, which
holds nothing Ring needs once no call is running.

## ring-server

- **Port 8080** is public. **Port 8081** is only for inside the cluster: ring-media's socket
  (`/internal/media`) and LiveKit's webhook (`/internal/livekit/webhook`). `/internal/*` does not
  exist on 8080.
- `ring-server serve` runs it, `ring-server migrate` prepares the database first.
- **Records:** `crates/ring-server/migrations/0001_records.sql` is today's SQLite database, table for
  table. What several copies share on top of that is in later files.
- **Events between copies** travel with Postgres `LISTEN`/`NOTIFY`. A copy that lost its listening
  connection closes its sockets with 1013, so its clients reconnect and read the state again.
- **A call changes under a lock in Postgres**, and what has to happen later (an invitation that
  expires, a device that did not come back) is a row with a due time that any copy picks up.
- **Refresh tokens** are used by one copy at a time. Two copies using the same one would sign the
  person out.

## ring-media

- Each copy opens one socket to a ring-server copy and says who it is (`worker_id`). ring-server
  stores which worker has which call, and passes a command to the ring-server copy that holds that
  worker's socket.
- When a worker stops answering, its calls go to another worker, which joins the running call.
- The recording goes to S3 in pieces while the call runs, so a worker that dies loses seconds.

## Calls

A device gets LiveKit's address and a token from ring-server and connects to `/rtc` on the backend's
address. Any LiveKit copy takes that connection and passes it to the copy that has the call. Sound and
video then go straight to that copy's machine, on 7882-7892/udp, 3478/udp (TURN) or 7881/tcp.
