Next: retry the Saket's Mac build after cleaning Ring's remote copy, then inspect any test failure.

# Ring pod takeover

Branch `next/pods` is clean after the takeover status commits. Saket's Mac compiled the corrected
server and clippy passed. Its Linux build could not copy the binaries because Docker storage was
full, so the API, restart, and move-data stages did not run on this attempt.

The earlier GitHub server/move job for `51884508952` failed while its media/image job was still
running. Its log identified invalid UUID and stranger fixtures, a voicemail capability header
omission, a WebSocket scan assumption, a restart transcript listener, and an unsupported settings
idempotency check. Those fixture fixes are committed. No live address or real data is used by the
pod tests. The working scope is the server compile,
API/restart test, move-data test, Rust tests, finished image, and the branch pipeline with
deployment disabled.

Decisions carried forward from the handover are one `ring-server` copy with `update: stop_first`,
direct Postgres connections, and public Accounts URL configuration. Live calls and media remain
outside the first server pod proof.
