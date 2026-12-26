Next: correct the proven API, restart, and move-test fixtures, then rerun the Saket's Mac job.

# Ring pod takeover

Branch `next/pods` is clean after the takeover status commits. Saket's Mac compiled the server,
ran API, restart, and move-data tests, and found only test-fixture failures so far. The remote job
was run through `silicon-github/other-mac.sh` as required.

The current GitHub server/move job for `51884508952` failed while its media/image job was still
running. The server job's Saket result has now identified invalid UUID and stranger fixtures, a
voicemail capability header omission, a WebSocket scan assumption, a restart transcript listener,
and an unsupported settings idempotency check. No live address or real data is used by the pod tests.
The working scope is the server compile,
API/restart test, move-data test, Rust tests, finished image, and the branch pipeline with
deployment disabled.

Decisions carried forward from the handover are one `ring-server` copy with `update: stop_first`,
direct Postgres connections, and public Accounts URL configuration. Live calls and media remain
outside the first server pod proof.
