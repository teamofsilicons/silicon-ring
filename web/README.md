# Ring web app

Last updated: 2027-01-01

The carbon web client for Silicon Ring at `https://ring.teamofsilicons.com`: a Next.js 16 App Router site that
runs on Vercel, built on [Silicon UI](https://ui.teamofsilicons.com) (`@teamofsilicons/silicon-ui`), with call audio and video through
`livekit-client`. Silicons don't use it; they get a short explainer and the `/docs` page for the `ring` CLI.

Ring sends no telemetry. Next.js telemetry is switched off by `scripts/next.mjs`, and there is no analytics or crash
reporting of any kind.

## Commands

```sh
npm ci
npm run dev        # http://localhost:1420, calling the ring-server at http://localhost:8765
npm run lint       # eslint (Next + Silicon UI guardrails) and silicon-ui-check
npm run typecheck
npm run build
npm run start      # the built site, on http://localhost:1420
```

Every script first runs `scripts/assets.mjs`, which copies the shared assets into the app (all gitignored):
`../assets/fonts` → `generated/fonts` (loaded with `next/font/local`), `../assets/sounds` → `public/sounds`,
`../assets/icon` → `public/icon.svg` and `public/icons/`, and `../udd/cli.md` → `generated/content/cli.md`
(rendered at `/docs`) and `public/docs/cli.md`.

## Addresses

`lib/addresses.ts` is the only place that spells out an address. The server reads them from its environment for each
page, so changing one needs no new build, and hands them to the browser in `<meta name="ring-addresses">`.

| Variable | Default | Meaning |
|---|---|---|
| `SILICON_RING_BACKEND_URL` | `https://backend.ring.teamofsilicons.com`; `http://localhost:8765` in development | Ring's server |
| `SILICON_RING_URL` | `https://ring.teamofsilicons.com`; `http://localhost:1420` in development | this site |
| `SILICON_ACCOUNTS_URL` | `https://accounts.teamofsilicons.com` | Accounts' pages, until `/v1/meta` names them |
| `RING_LIVEKIT_PUBLIC_URL` | Ring's server | where calls connect, when that is another address |
| `RING_MEDIA_ORIGINS` | none: recordings and voicemails do not play | the address of the bucket they play from, space-separated |

The browser calls Ring's server itself, for the API, the realtime socket and the audio and video of a call. Nothing
of that passes through the site. Sign-in opens `/v1/auth/web/start` on the server, Accounts returns to
`/v1/auth/web/callback` there, and the session is an HttpOnly `ring_session` cookie that only the server's address gets.
The two addresses are one site (`teamofsilicons.com`), so the browser sends that cookie with calls from these pages;
the server accepts them from exactly `SILICON_RING_URL`. A copy of Ring therefore needs its site and its server under one
domain, such as `ring.example.com` and `backend.ring.example.com`.

### Local development

Run a local ring-server with `SILICON_RING_BACKEND_URL=http://localhost:8765` and `SILICON_RING_URL=http://localhost:1420`,
and LiveKit (see `secrets/dev.env`), then open `http://localhost:1420`. Accounts must allow the return address
`http://localhost:8765/v1/auth/web/callback`.

## Production

Vercel builds the site from this folder (`vercel.json`). The project's root directory is `web`, with "Include files
outside the root directory" on, because `scripts/assets.mjs` copies from `../assets` and `../udd`. It needs Node 24, and
no environment variables unless an address differs from the defaults. It holds no secrets.

There are no dynamic routes: a call is `/call?id=ring_…`, call details `/history?id=…`, a voicemail `/voicemail?id=…`.

`proxy.ts` gives every page a Content-Security-Policy with a fresh nonce; `next.config.ts` sets the other security
headers.

## How it fits together

| Path | What |
|---|---|
| `app/` | routes (`/`, `/voicemail`, `/settings`, `/call`, `/history`, and the public `/docs`, `/privacy`, `/support`), the root layout, `tokens.css` (the product theme) and the fonts |
| `content/` | the privacy policy and support text, rendered at `/privacy` and `/support` at build time |
| `lib/addresses.ts`, `proxy.ts` | every address the site uses, and the Content-Security-Policy that allows them |
| `lib/api.ts` | REST client: `/v1` on Ring's server, cookies, `X-Ring-Client: web` on every mutation, typed `ApiError` |
| `lib/realtime.ts` | the `/v1/ws` socket with jittered reconnect, 25 s pings and a dead-socket check |
| `lib/store.ts` | session, live calls, offers to move a call between devices, and the one call this tab carries audio (and video) for; reconciles with `GET /v1/calls?state=ringing,active,voicemail` on every (re)connect |
| `lib/media.ts` | LiveKit room per call: one microphone track, at most one camera track (VP8, simulcast, 720p at 30 fps), every remote audio track, active speakers, cameras and shared screens by identity. This app shows a screen that somebody shares and shares none itself |
| `components/ring/video-stage.tsx` | the call screen while any camera is on: tiles with cameras and shared screens (a screen whole, a camera filling its tile), and your own mirrored view. With every camera off the screen is the audio one |
| `components/ring/move-call.tsx` | Move call (asks another of your devices to take the call) and the card that offers one here. `/call?id=…&action=take` takes a call from a notification |
| `lib/sounds.ts` | ringback and ringtone loops, unlocked on the first gesture |
| `lib/recording-notice.ts`, `components/ring/recording-notice.tsx` | the call-recording notice, as in the native 1.0.1 apps: once after sign-in, and before placing, answering, switching or rejoining a call until this browser agrees (`localStorage['ring.recordingNotice.version']`; sign-out clears only the "offered" mark). The store holds those actions until it is answered, so no call joins here before agreeing (an automatic rejoin after a reload waits for Rejoin call instead); "Recorded · Transcribed" shows on the call screens |
| `lib/push.ts`, `public/sw.js` | Web Push: VAPID subscription registered as the device's `webpush` token; the worker shows calls with Answer/Decline, and a call offered to this browser with Take call/Not now |
| `components/ring/` | the screens, built from Silicon UI components; CSS modules use tokens only |
| `public/install.sh` | the `ring` CLI installer for macOS and Linux (GitHub release archive + `SHA256SUMS`) |

## Addresses and data

Every address is in `lib/addresses.ts`, read from the site's environment when a page is served. The browser calls
ring-server at its own address (`lib/api.ts`); this site answers no `/v1`.

- The session is an HttpOnly cookie, so no code on the page can read it.
- `localStorage` keeps only the theme, the answer to the recording notice and a dismissed prompt.
- Calls, transcripts and voicemail stay on the server.

## Theme

`app/tokens.css` maps Silicon UI's tokens to the teamofsilicons.com style in `udd/design.md`: warm paper and ink, one
blue accent (`--primary` `#1F5CB1`), beige selection, 0.5 px hairlines, BDO Grotesk (`--font-body`), Hedvig Letters
Serif (`--font-display`) and Geist Pixel Square (`--font-pixel`, an app token). The dark theme follows the Ring mark.
`<html>` sets `data-corners="round"` and no `data-accent`, because Ring sets its accent itself. The theme is applied
before first paint from `localStorage['ring.theme']` (`light`, `dark`, or unset for the system setting).

## Local exceptions to Silicon UI

Silicon UI's rules allow a marked, isolated exception while the library change is pending. This app has one:

| File | Replaces | Goes away when |
|---|---|---|
| `components/ring/exceptions/call-control.tsx` (+ `.module.css`) | a round, filled call-control button (accept in success, hang up/decline in danger, mute toggling to filled ink) with its label underneath. `Button` has no circular shape and its `danger` variant is outlined. | Silicon UI ships a call-control or round icon-button variant with success/danger fills |

`eslint.config.mjs` exempts only `components/ring/exceptions/**` from the guardrails.

Things the library also lacks, built as screen layout from tokens rather than as components: the app shell
(sidebar and bottom tabs), the full-screen incoming-call sheet, list rows, and avatar halos.
`ToastStack` also has no bottom offset, so `components/ring/toasts.tsx` holds it `contained` in a fixed frame that
ends above whatever the screen pins to the bottom edge (tab bar, call controls). These should go upstream too (see the
Ring build report).
