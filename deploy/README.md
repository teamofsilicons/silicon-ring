# deploy

Last updated: 2026-12-26

Everything that puts Ring on its production host and keeps it running there. An operator runs these scripts
from the repository's top folder with AWS credentials. The step-by-step runbook, with rollback and
troubleshooting, is [`docs/operations.md`](../docs/operations.md); this page explains the files.

## How it works

Production is one arm64 Linux host behind Caddy, made by the CloudFormation stack `silicon-ring`. There is no
SSH: every command goes through AWS Systems Manager.

A release, `deploy/deploy.py release`:

1. Packs `dist/server` (the two programs) and this folder into one archive. The web app is not in it: that runs on
   Vercel.
2. Uploads it to S3 and runs `install-release.sh` on the host.
3. The host checks the archive, writes the settings from the secret (`render-config.py`), copies the database,
   switches the `current` link, restarts the services and checks their health.
4. If anything fails, it puts the previous release, settings and database back.

| File | What it is |
|---|---|
| `deploy.py` | the operator's command: `package`, `release`, `rollback`, `status`, `logs`, `backup`, `stack` |
| `install-release.sh` | the part that runs on the host, and the pinned Caddy and LiveKit versions |
| `secrets.py`, `render-config.py` | build the production secret; turn it into settings files on the host |
| `stack.yaml` | the AWS resources: host, address, firewall, S3 bucket and its rules, permissions |
| `Caddyfile` | the web addresses, and which program answers each path |
| `livekit.yaml.tmpl` | LiveKit's settings |
| `systemd/` | the services (`caddy`, `livekit`, `ring-server`, `ring-media`) and the daily backup |
| `backup.py` | copy the database to S3, or restore it |
| `ting-types.json`, `ting-types.py` | the notifications Ring may send through Ting, and registering them |
| `apps/`, `appstore/` | texts and pictures for Silicon Apps and Apple's App Store |
| `demo-silicon/` | the silicon that Apple's reviewers can call; see its [README](demo-silicon/README.md) |

## Run and test

```sh
deploy/deploy.py status                 # reads only
deploy/deploy.py logs --unit ring-server --lines 100
deploy/deploy.py stack                  # previews a change to the AWS resources
shellcheck deploy/*.sh && python3 -m py_compile deploy/*.py   # what GitHub checks
```

`release`, `rollback`, `stack --execute`, `secrets.py --apply` and `ting-types.py --apply` change production.
Merging to `main` deploys nothing.

## Settings and addresses

- The host answers only on `backend.ring.teamofsilicons.com` (`Caddyfile`). `secrets.py` tells the server its own
  address and the site's.
- All runtime settings are one secret in AWS, `silicon-ring/production`. `secrets.py` shows only key names, and
  builds it from the private `secrets/` folder, which is never committed.
- A new setting must be added to `secrets.py` and to the lists in `render-config.py`.

## Where data is kept

On the host: `/var/lib/ring` (database, files being recorded), `/var/backups/ring` (copies made before each
release), `/etc/ring` (settings), `/opt/ring/releases` (the last releases). In S3: releases, daily backups (35
days) and the recordings, which move to an archive after a day and are never deleted by a rule.

## Things that surprise people

- **Every release restarts ring-server, and that ends live calls.** The scripts do not check for calls: look
  first. LiveKit restarts only when its program or settings changed.
- `/internal/…` must never be reachable from outside. `Caddyfile` answers it with 404.
- A new notification type must be registered with Ting before the release that sends it.
- Host scripts run on Python 3.9 with nothing installed besides the AWS CLI.
- `secrets.py` rebuilds the whole secret each time. A key it does not know disappears.
