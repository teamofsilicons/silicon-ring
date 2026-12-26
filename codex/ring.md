Next: push the fixed pod proof and verify the GitHub ARM image workflow.

# Ring pod takeover

Branch `next/pods` is clean after the takeover status commits. After Docker cache cleanup, Saket's
Mac compiled both Linux binaries. The final remote proof passed the compile, 328 API checks, 49
restart checks, and 83 move-data checks. Move-data copied the 1.3.0 database into Postgres 18,
repeated without changes, left the old database unchanged, and passed the refusal-after-use check.
The first retries hit a full 44 GB Colima Docker disk. Only Ring's unused build volumes and Docker
build cache were removed. The final run stored build output on the Mac-mounted filesystem and
completed with exit 0.

The earlier GitHub server/move job for `51884508952` failed while its media/image job was still
running. Its log identified invalid UUID and stranger fixtures, a voicemail capability header
omission, a WebSocket scan assumption, a restart transcript listener, and an unsupported settings
idempotency check. Those fixture fixes are committed. The WebSocket predicate is fixed. The
remaining API failures were test assumptions. Leaving either participant leaves one person and
ends this direct call, so the second leave returns `call_ended`; recording playback uses the
existing Opus capability header. No live address or real data is used by the pod tests. The
working scope is the server compile,
API/restart test, move-data test, Rust tests, finished image, and the branch pipeline with
deployment disabled. The proof used stand-ins and no live call.

Decisions carried forward from the handover are one `ring-server` copy with `update: stop_first`,
direct Postgres connections, and public Accounts URL configuration. Live calls and media remain
outside the first server pod proof.
