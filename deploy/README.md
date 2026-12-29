# deploy

Last updated: 2026-12-29

Deployment manifests, tests, and platform metadata for Silicon Ring. Production runs in the cluster
from one container image (`Dockerfile`) deployed by `.github/workflows/backend.yml`. The runbook is
[`docs/operations.md`](../docs/operations.md); pod mechanics are in [`pods/README.md`](pods/README.md).

## Active files

| Path | What it is |
|---|---|
| `pod.yaml` | Pod specification for the cluster: `ring-server`, `livekit` and `media` workers, ports, S3 rights, env vars and secrets |
| `pods/` | Container config (`livekit.yaml`) and verification scripts (`test.sh`, `api-test/`, `two-copies.sh`, `move-test.sh`, `pod-call/`) |
| `ting-types.json`, `ting-types.py` | The 13 Ting notification types Ring sends, and the script that registers them |
| `apps/`, `appstore/` | Copy and assets for Silicon Apps and Apple's App Store |
| `demo-silicon/` | Documentation for the demo silicon (`si:ring-demo`) used by App Store review |

## Run and test

```sh
deploy/pods/test.sh <image>                     # full container gate: api-test, move-test, two-copies.sh
deploy/ting-types.py                            # read-only plan of Ting types
shellcheck deploy/pods/test.sh && python3 -m py_compile deploy/*.py deploy/pods/api-test/*.py
```

Pushes to `staging` deploy to the staging cluster; pushes to `main` deploy to production and Vercel
(`.github/workflows/backend.yml`).

## Legacy single-host files (kept temporarily)

The retired EC2/Caddy host scripts remain in this folder temporarily and are no longer used for
production deploys: `Caddyfile`, `stack.yaml`, `systemd/`, `livekit.yaml.tmpl`, `deploy.py`,
`install-release.sh`, `render-config.py`, `secrets.py`, and `backup.py`.
