# Ring for iPhone, iPad and Mac

Last updated: 2027-01-01

Native SwiftUI apps for carbons. One xcodegen project builds two targets from shared code:

| Target | Platform | Notes |
|---|---|---|
| `Ring-iOS` | iPhone and iPad (iOS 17+) | PushKit VoIP → CallKit (calls are logged in the Phone app's Recents), LiveKit audio through the CallKit audio session, sidebar layout on iPad |
| `Ring-macOS` | Mac (macOS 14+, native SwiftUI + AppKit) | Menu bar + main window, login item, persistent WebSocket, floating ringing panel, time-sensitive notifications |

`RingKit/` is compiled into both: the API models (mirroring `udd/api.md`), the API client, the realtime WebSocket, sign-in (Silicon Accounts with PKCE), the LiveKit call media, the app model and every screen. Colours, fonts, the app icons and sounds come from `../assets` (see `udd/design.md`).

| Folder | Contents |
|---|---|
| `RingKit/Models` | Codable mirrors of the wire types, realtime frames and push payloads |
| `RingKit/Networking` | `APIClient` (async/await, Bearer token, error bodies) and `RealtimeConnection` (`/v1/ws` with ping, backoff, network and wake reconnects) |
| `RingKit/Auth` | PKCE sign-in through `WebAuthenticationSession`, Keychain session storage |
| `RingKit/Calls` | `CallMedia` (LiveKit 2.17.0; the microphone is published with platform voice processing, Opus 32 kbps, RED on, DTX off; the camera as VP8 with simulcast, up to 1280x720 at 30 fps, with adaptive stream and dynacast), `SharedScreen` (ScreenCaptureKit and the system's own picker), `CallSession`, the `CallSystem` protocol the platforms implement |
| `RingKit/App` | `AppModel`: session, history, rings, call flows, the camera and the shared screen (`AppModel+Video`), moving a call between devices (`AppModel+Offers`), reconciliation |
| `RingKit/Views`, `RingKit/Design` | Every screen, the design tokens and components |
| `iOS/` | App entry, `CallKitBridge` (PushKit + CallKit), the speaker control (earpiece/speaker on iPhone, always speaker on iPad) |
| `macOS/` | App entry, menu bar, `MacCallSystem` (ringing panel, notification, ringtone), login item |

## Build

```sh
cd apple
xcodegen                      # regenerates Ring.xcodeproj from project.yml

# iPhone and iPad
xcodebuild -project Ring.xcodeproj -scheme Ring-iOS -configuration Debug \
  -destination 'generic/platform=iOS' -allowProvisioningUpdates build

# Mac
xcodebuild -project Ring.xcodeproj -scheme Ring-macOS -configuration Debug \
  -destination 'platform=macOS' -allowProvisioningUpdates build
```

Install on a device (it must be unlocked):

```sh
xcrun devicectl device install app --device <udid> <DerivedData>/Build/Products/Debug-iphoneos/Ring.app
xcrun devicectl device process launch --device <udid> com.teamofsilicons.ring
```

## Video and moving calls

- Video and Move call show only on a server whose `/v1/meta` lists `video` and `handoff` in `features`; without them the apps are voice only, as before.
- Camera access is asked for when a call first wants the camera, after the microphone and never in the way of the sound. On iOS the camera starts only while the app is on screen, pauses in the background and comes back with the app. Voicemail turns it off.
- A device asked to take a call shows a prompt over the app, and a notification (category `RING_HANDOFF`: Take call, Not now) when the app is not in front: the server's `call.handoff` push on iOS, one the app posts itself on a Mac that is running.
- `com.teamofsilicons.ring:/call/<ringid>` opens a call: it is taken at once when it stands offered to this device, and otherwise its details open, with the banner to switch while another device carries it.

## People and sharing the screen

- People on a call takes somebody off it (`remove`), Recents and a call's details offer Join on a call that is still going (`join`), and the call screen shares the screen (`screen_share`): each only on a server whose `/v1/meta` lists that feature.
- What to share is chosen in the system's picker (`SCContentSharingPicker`), so the Mac needs no screen recording permission. On iPhone and iPad this exists from iOS 27, with the `screen-capture` background mode; on earlier versions Share screen does not show. There is no broadcast extension.
- A person sends one picture: sharing turns the camera off, and turning the camera on ends the sharing. The screen goes out at up to 1920x1080 and 15 pictures a second, without its sound. A still screen is sent again about once a second, because a silicon looks at the newest picture.
- The simulator has no ScreenCaptureKit; a Debug build draws a screen there.

## Testing without a camera or microphone

Debug builds take launch arguments (`RingKit/Support/DevHooks.swift`) that sign in with a development session, place, answer, join, offer and move calls, share the screen, and, with `-RingDevMedia YES`, use a drawn picture as the camera, keep the audio engine off and ring silently. The simulator always draws its camera. To run a Mac build next to an installed Ring, give it its own identity with `PRODUCT_BUNDLE_IDENTIFIER=com.teamofsilicons.ring.dev`: settings and the Keychain session go by the bundle id.

## Servers

Debug builds talk to `http://127.0.0.1:8765` by default, or to `RING_DEV_BACKEND_URL` when passed as an Xcode build setting (for example, `RING_DEV_BACKEND_URL=http://<lan-ip>:8765` for a phone on your Wi-Fi; Debug builds enable `NSAllowsLocalNetworking`). Release builds talk to `https://backend.ring.teamofsilicons.com`. Every address is in `RingKit/Support/Endpoints.swift`.

Companies that run their own Ring change the server in Settings → About → Server, or with Server on the sign-in screen. On the Mac, `-ring-backend-url URL` and then `SILICON_RING_BACKEND_URL` come before the saved server. It must be `https`, or `http` to the device itself; Debug builds take any `http`. Changing the server signs out, because sessions belong to the server that issued them. Debug and Release builds save it apart, so one never picks up the other's.

## Where data is kept

- The Ring session: the Keychain. On iPhone and iPad it stays on that device.
- Settings, and the answer to the recording notice: `UserDefaults`.
- Calls, transcripts and voicemail stay on the server.

## Signing and push

- Team `LTBSK59BJ2`, bundle id `com.teamofsilicons.ring` on both platforms, automatic signing.
- iOS reads the APNs environment from `embedded.mobileprovision` and registers both its VoIP and alert tokens with `PUT /v1/devices/current`.
- Mac Debug builds use `macOS/Ring-Debug.entitlements` (no push, no time-sensitive), so they sign without a provisioning profile: this Mac is not registered in the developer account, and registering it (`xcodebuild … -allowProvisioningDeviceRegistration`) is a change to the account that is left to its owner. Release builds use `macOS/Ring.entitlements` and need a Developer ID (or Mac development) profile with `aps-environment`; the Mac only gets APNs alert pushes with such a profile. While Ring runs, the Mac rings through its WebSocket, so push is only the fallback for when it is not running.

Ring sends no telemetry.
