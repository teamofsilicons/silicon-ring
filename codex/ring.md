Next: read Saket's Mac compile/API/move result, then fix only errors it proves.

# Ring pod takeover

Branch `next/pods` is clean at `3748cd7`. The handover says the first server compile has not
completed yet and no API or move test has run against the real server. The remote job is queued
through `silicon-github/other-mac.sh` as required.

The current GitHub server/move job for `51884508952` failed while its media/image job is still
running. The failed-job log is not available until the run ends, so its cause is not assumed here.
No live address or real data is used by the pod tests. The working scope is the server compile,
API/restart test, move-data test, Rust tests, finished image, and the branch pipeline with
deployment disabled.

Decisions carried forward from the handover are one `ring-server` copy with `update: stop_first`,
direct Postgres connections, and public Accounts URL configuration. Live calls and media remain
outside the first server pod proof.
