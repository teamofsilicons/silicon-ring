Next: rerun the handoff and recording fixes on Saket's Mac, then move on to the image proof.

# Ring pod takeover

Branch `next/pods` is clean after the takeover status commits. After Docker cache cleanup, Saket's
Mac compiled both Linux binaries. API reached 323 checks with one expected leave-order failure, one
Opus capability omission, and the resulting restore coverage gap. Restart passed 49 checks, and
move-data passed 83 checks including the 1.3.0 copy, repeat, and refusal checks.

The earlier GitHub server/move job for `51884508952` failed while its media/image job was still
running. Its log identified invalid UUID and stranger fixtures, a voicemail capability header
omission, a WebSocket scan assumption, a restart transcript listener, and an unsupported settings
idempotency check. Those fixture fixes are committed. The WebSocket predicate is fixed. The
remaining API failures were test assumptions. Leaving Ada before Bob correctly ends a one-person
call, and recording playback needs the existing Opus capability header. No live address or real
data is used by the pod tests. The working scope is the server compile,
API/restart test, move-data test, Rust tests, finished image, and the branch pipeline with
deployment disabled.

Decisions carried forward from the handover are one `ring-server` copy with `update: stop_first`,
direct Postgres connections, and public Accounts URL configuration. Live calls and media remain
outside the first server pod proof.
