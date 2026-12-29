# Ring in pods

Last updated: 2026-12-29

How Ring runs in cluster pods that can start and stop at any time. See
[`docs/operations.md`](../../docs/operations.md) for the operations runbook and
[`deploy/pod.yaml`](../pod.yaml) for the pod specification.

## Three programs

| Program | What it does | How many copies | How it stops |
|---|---|---|---|
| `ring-server` | API, realtime sockets, everything that is stored | one to six; any copy answers any request | within 25 seconds; clients reconnect to another copy. Calls go on meanwhile |
| `ring-media` | silicon representatives, recording, voicemail, speech-to-text | any number; each call belongs to one | takes no new calls and keeps the ones it has until they end |
| LiveKit | sound and video between the people on a call | one per call server | the same |

An update starts new copies beside the old ones, for all three. An old ring-server hands everything
over and ends; an old LiveKit or ring-media keeps its calls until they are over.

LiveKit stays at one copy per call server. Sound and video go straight from people's devices to ports
of that server, with fixed numbers, and two programs cannot have the same port. More copies need more
call servers; they find each other through Valkey, and each call is on one of them.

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
- **A start with nothing in memory** goes on where the last server stopped: due timers run late but
  once, and ring-media connects again and repeats what nobody confirmed. After about 20 seconds the
  running calls are compared with who LiveKit says is in their rooms, because whoever left meanwhile
  was reported to nobody. Somebody who is missing gets 30 more seconds and is asked for once more.
  When LiveKit does not answer, nothing happens.
- **What each copy has in memory** is only its own sockets, and copies of something stored elsewhere,
  such as Accounts' public keys. Whatever other copies must know too is in Postgres.
- **A copy opens 5 connections to Postgres** (`RING_DATABASE_CONNECTIONS`), so 30 with six copies, and
  twice that for a moment during an update.
- **Postgres is reached directly.** `LISTEN` and the limits a connection starts with do not work
  through a pooler that shares connections between transactions, RDS Proxy included.

### Several copies

Proven with real copies by `api-test/run.sh`, which every pull request runs:

| What happens | What people notice |
|---|---|
| Something changes on one copy | the sockets on every copy hear it, once and in the right order, also when it is longer than the 8000 bytes a notification holds |
| A copy loses its listening connection | its sockets close with 1013 and connect again. The copy takes new ones after less than a second |
| A copy is killed | its requests fail once. Its devices connect to another copy; one that does not still counts as online for up to 20 seconds |
| A command is for a ring-media whose socket is on another copy | nothing; it arrives there |
| The copy that holds ring-media's socket is killed | nothing; ring-media connects to another copy and gets what waited for it |
| A timer is due, and the copy that set it is gone | nothing; another copy does it, once |
| An update | no request fails, no message is lost or doubled, every socket closes once with 1013 |

**During an update the old and the new version run side by side on one database.** `migrate` of the new
one runs first, while the old one works. So a change of the database must not disturb the version before
it: add columns and tables in one release, stop using the old ones, and remove them in the next. A
column or table that the old version still reads or writes must stay as it is. `OLD_IMAGE=<the image that
runs now> deploy/pods/api-test/run.sh IMAGE` tests an update from that image.

## ring-media

- Each copy opens one socket to a ring-server copy and says who it is (`worker_id`, new for every
  process). ring-server stores which worker has which call, and passes a command to the ring-server
  copy that holds that worker's socket.
- When a worker stops answering, its calls go to another worker, which joins the running call.
  LiveKit lets nobody be in a call twice, so an old worker that still lives is put out and leaves
  without a word.
- **Results are confirmed.** ring-media follows each one with a ping, and sends again on the next
  connection what was never answered. So ring-server can hear the same thing twice.
- **On SIGTERM** `/readyz` says 503 and ring-server hears `draining`. The worker takes no new calls,
  still obeys commands for the ones it has, and ends with the last of them. After
  `RING_MEDIA_DRAIN_SECONDS` (default 17,700, five minutes less than the pod's 18,000) it leaves its
  calls to another worker.
- `/healthz` and `/readyz` are on port 8080. Ready means: connected to ring-server and not stopping.
- **On its disk** are only scratch files of a single task, in `/tmp/ring-media`: a voicemail until it
  is stored, and audio that is being converted. A WAV is 345 MB for an hour of call, and one is made
  at a time.

### Recordings

The recorder mixes everybody into one track and compresses it while the call runs. Every four seconds
or so it stores a piece under `pieces/<call>/`. The newest 23 seconds wait in memory first, because
the start of somebody's first sentence can arrive late and is then mixed in where it belongs.

When the call is over, the pieces become one file, `calls/<call>.m4a`, the same kind of file as
before. They are deleted only after S3 has confirmed its checksum. The file's metadata says which
pieces are in it, and it is only written if nobody wrote it meanwhile, so it does no harm when two
workers do this, or one does it twice.

| What happens | What is lost |
|---|---|
| A worker dies during a call | less than 30 seconds; the next worker adds its pieces after the old ones |
| A worker dies after the call, before the file is ready | nothing; ring-server sends `recorder.start` with an empty token, and any worker makes the file |
| S3 is away, or rights are missing | nothing while the worker runs: it keeps the compressed audio (11 MB an hour) and goes on trying |
| LiveKit is away for a moment | what was said meanwhile; the recorder joins again |

A voicemail is short and is stored when it is complete. If its worker dies before that, it is lost,
as today.

### What is in the bucket

`deploy/pod.yaml` lists which program reads, writes, lists and deletes what. Three things matter for
whoever sets up the bucket:

- **`pieces/` must never expire or be archived.** A piece can be the only copy of what was said.
  `greetings/`, `voicemail/` and `kept/` must not be archived either.
- `calls/` goes into the archive class after a day and `playback/` expires after a day, as today.
- All programs need `s3:ListBucket` on the whole bucket, without a condition on the prefix. Without
  it, a file that is not there looks like a missing right.

Greetings are kept under the digest of their voice and text, so every worker finds them. Those that
nobody used for 30 days are deleted by the workers themselves.

## Calls

A device gets LiveKit's address and a token from ring-server and connects to `/rtc` on the backend's
address. Any LiveKit copy takes that connection and passes it to the copy that has the call. Sound and
video then go straight to that copy's machine, on 7882-7892/udp, 3478/udp (TURN) or 7881/tcp.

- `deploy/pods/livekit.yaml` is in the image. What differs from place to place comes from the
  environment; the file lists the names.
- **The call servers** are a small group of their own, with public addresses. Each runs one LiveKit
  copy, which gets ports of the server with the same numbers, and ring-media beside it. One server is
  normal, two during an update.
- LiveKit itself has only a private address. It asks STUN servers on the internet for the public one
  when it starts, and does not start without an answer. `NODE_IP` together with
  `LIVEKIT_RTC_USE_EXTERNAL_IP=false` gives it the address instead.
- LiveKit tells each device its own public address for TURN (`turn:<address>:3478`), not a name. So
  the load balancer never sees UDP.
- ring-media reaches LiveKit over its private address, also when the call is on another call server.
- LiveKit sends its webhooks to `http://ring:8081/internal/livekit/webhook`, so ring-server needs to
  be found as `ring` inside the cluster.

### An update

New copies start beside the old ones and take every new call. The old ones get SIGTERM, keep their
calls and end with the last one, after five hours at the latest. Nobody has to wait for that.

The load balancer cuts the connections to an old copy much earlier. That is only the connection on
`/rtc`; sound and video do not use it. The device connects again through a new copy, which passes
everything on to the old one.

### When something dies

`two-copies.sh` holds real calls on two copies of LiveKit and ring-media, whose ports are ports of the
machine, as on the call servers. On GitHub on 26 December 2026, everything it checks passed:

| What happens | What people on the call notice |
|---|---|
| An update during a call | nothing. Everybody hears everybody, the recording has it all, and a new call is on a new copy |
| The load balancer cuts a device's connection | nothing; it connects again through another copy |
| ring-server is gone for 30 seconds | nothing. It then notices who left meanwhile |
| A ring-media copy is killed | nothing; another one goes on with the recording |
| A LiveKit copy is killed | silence of 3 and 11 seconds, then the call goes on, on the other copy |
| Every call server is gone, and a new one starts | silence until then. Then the call and its recording go on. The recording lacks up to 30 seconds from before |
| The same, but nobody comes back to the call | the call ends within 3 and a half minutes |
| LiveKit's Valkey starts again and is empty | nothing. But while two LiveKit copies run, somebody who joins that call later can end up alone: this happened in one of two tries. New calls work |
| A device gets through only with TURN | nothing |

Not proven yet: LiveKit 1.14.1 with the installed iPhone and Android apps. Make one call with each.

## Testing

`deploy/pods/test.sh IMAGE` runs the required backend tests against a finished image:

- `api-test/run.sh` calls every address of the API on two copies of ring-server in turn, kills and stops
  both in the middle of work, lets single copies die, and updates them all (see "Several copies").
- `move-test.sh` moves a made-up database of Ring 1.3.0 with every kind of record, starts the server
  on the copy and reads everything back through the API. `RING_SERVER` and `RING_MOVE_DATA` name two
  images, or two Linux programs, when there is no image with both.
- `two-copies.sh` holds real calls on two copies of LiveKit and ring-media, with read-only disks,
  behind a stand-in for the load balancer. Docker must run on the same machine, because it gives that
  machine one more address for each LiveKit copy. It needs a test client (`pod-call/`), which it builds
  from this folder if it is not there. With `PARTS="hear update"` it runs only these parts. Most parts
  use a stand-in for ring-server, so that the test decides what the workers do; the parts `server`
  and `crashed` use the real one. `test.sh` runs `api-test/run.sh`, `move-test.sh`, and
  `two-copies.sh` together so every release proves that real calls work end-to-end. It holds the calls in
  two lanes at the same time, because one after the other they take almost half an hour.

`test-move-data.sh` tests `ring-move-data` with Rust on your own computer. On GitHub,
`.github/workflows/pod.yml` does all of it when it is started by hand (Actions, Pod, Run workflow).

## Moving today's data

`ring-move-data` copies the SQLite database into Postgres and the audio that is still on the server
into S3. It opens the old data read-only and never changes it.

1. Stop the old ring-server, so that nothing is written after the copy.
2. `ring-server migrate` with the new `DATABASE_URL`.
3. `ring-move-data --from ring.sqlite3` with a backup of the old database, or with the file itself
   and its `-wal` next to it. It copies in one transaction, so either everything is there or
   nothing, then compares every row's checksum and stops at the first difference. It can run again:
   rows that are there already stay as they are, and different ones are an error.
4. `ring-move-data --media-dir <folder>` for the audio the old ring-media could not store. It goes to
   `kept/` in the bucket, and its call stays "failed". Only this needs S3.
5. Copy the bucket, then start ring-server.

The records hold only file names, with their prefix, never a bucket, region or address. So
`RING_S3_PREFIX` stays the same, and for the bucket:

- **Every file must be in the new bucket before ring-server starts.** It forgets a recording somebody
  asked for from the archive when the file is not there, and that person never hears of it.
- S3 cannot copy a file that is in the archive. It has to be restored first, which takes about 12
  hours, and `aws s3 sync` leaves such files out with only a warning.
- `calls/`, `recordings/`, `voicemail/` and `kept/` move, with their content types. `playback/` does
  not have to.

- Every program that opens Postgres takes an address that ends with
  `?sslmode=verify-full&sslrootcert=/certificates/rds.pem`.
- In the image it is `/ring-move-data`. `--check-only` compares and copies nothing.
- It works on a private copy of the database in the temporary folder, so there must be as much room
  there as the database is large. Only a SIGKILL leaves that copy behind.
- It never prints what is in a row, only its table and key.

## What surprises people

- **A lost LiveKit copy** is noticed by devices within seconds, but the call's state was in it.
- LiveKit closes a room when nobody is in it for a while, and it does not count recorders and
  representatives. After LiveKit itself had to start again, they are back before the people. So
  ring-server gives each room a time longer than any call (`crates/ring-server/src/livekit.rs`).
- LiveKit's port 7880 answers "Not Ready" at `/` while Valkey is away, although its calls go on. A
  health check on that address would end them.
- LiveKit prefers the copy a call is already on, even one that is stopping. So somebody who joins an
  old call during an update still lands in the right one.
