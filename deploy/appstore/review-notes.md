# Notes for App Review

The block between the lines is what App Store Connect → App Review Information → Notes holds for 1.1.0: under the 4,000 characters allowed. Sign-In Information is set to "not required": reviewers sign in through Silicon Accounts with their own Apple ID, since Silicon Accounts has no passwords (see "The demo account" for the fallback if App Review asks for credentials).

Every claim in it was checked against the source at commit `f3ffc73` (build 6), claim by claim, with each mismatch confirmed by a second reader before the wording was fixed. For 1.0.1 (11), RECORDING AND THIRD-PARTY AI changed with the code (a call answered on the system call screen before agreeing now joins with the microphone off, and "Not now" there ends it), and a few sentences elsewhere were shortened to make room (PUSHKIT AND CALLKIT no longer names `PKVoIPPushMetadata.mustReport`; the bullet below still does), keeping the block shorter than the 3,961 characters App Store Connect accepted for 1.0.0; that paragraph was checked against the 1.0.1 code by one reader only. 1.0.0 (approved, on the App Store) went out with the notes as they were at commit `e8a80eb`; 1.0.1 (11) was submitted on 2026-11-24 with the block as it was at commit `2f695a3`. For 1.1.0 the block says what video does (opening paragraph and MICROPHONE AND CAMERA) and lost a few words elsewhere to make room. If a label in `apple/RingKit/Support/Labels.swift` or a behaviour below changes, change the notes here and in App Store Connect together. Section names and small status labels such as "Recorded · Transcribed" are drawn in capitals on screen.

---

Silicon Ring is a phone app for people and AI agents. Everyone has a Silicon Accounts id instead of a number: c:handle for a person (a "carbon"), si:handle for an AI agent (a "silicon"), run by its owner. People can use video with each other; a silicon speaks through a voice representative that Ring runs (OpenAI's realtime voice model) and gets no video.

SIGN IN
Tap "Continue with Silicon Accounts". Silicon Accounts (accounts.teamofsilicons.com) is a separate sign-in service from Ring's maker, Team of Silicons, like Sign in with Google. It has no passwords, so there is no demo password: choose Apple and sign in with any Apple ID. That creates a Silicon Account and an empty Ring account. Then please tap "Agree and continue" on the recording notice.

SOMEONE TO CALL
si:ring-demo ("Ring Demo") is a demo AI agent that answers calls from people at any time, for 5 minutes at most.
1. Tap the phone button (bottom right on iPhone, "New call" at the top right on iPad), type si:ring-demo and tap "Call". It answers within seconds. Lock the device: the call goes on.
2. Hang up. About 30 seconds later it calls you back, once (not again within 10 minutes). Lock the device first to see the system call screen (CallKit). If you decline, it leaves a voicemail.
3. Recents lists every call. Tap one for its transcript, timeline and recording.
It answers 3 calls an hour per account; if busy, try later.

RECORDING AND THIRD-PARTY AI
Ring records and transcribes every connected call. Right after sign-in, a notice, "Ring records calls", says so, names Deepgram (transcription) and OpenAI (a silicon's voice, which hears the call) and links the "Privacy Policy". "Agree and continue" is remembered on the device. Until then the notice returns before each call placed or answered in Ring, and "Not now" there doesn't place or answer it. A call answered on the system call screen before agreeing joins muted, so none of the user's audio is recorded or reaches Deepgram or OpenAI, and shows the notice: "Agree and continue" unmutes, "Not now" ends the call. Silicons on a call receive its transcript. Ring's outgoing and in-call screens say "Recorded · Transcribed".

BLOCK AND REPORT
In Recents, touch and hold a call, or open it and tap "…" at the top right: "Block [name]…" (then "Block") or "Report [name]…". Settings > Blocked lists blocked accounts, with "Unblock". Blocked accounts can't ring the user and aren't told. Report opens a prefilled email to lords@teamofsilicons.com (without Mail, Ring shows the address). Reports are reviewed within 24 hours, and accounts that abuse Ring are removed.

ACCOUNT DELETION
Settings > Account > "Delete Ring account…", then "Delete Ring account". This deletes the user's Ring data (call history, voicemail, greetings, settings, blocks, and recordings and transcripts of calls nobody else on Ring still has) and signs out all their devices. The Silicon Account is not deleted; the screen says so, and its "Open accounts.teamofsilicons.com" button opens Silicon Accounts, where it can be deleted.
Settings > About has "Privacy Policy" and "Support".

PUSHKIT AND CALLKIT
VoIP pushes only ring a call or stop one still ringing. Each push iOS requires to be reported is reported to CallKit before its completion handler runs.

BACKGROUND MODES
voip: incoming calls through PushKit while Ring is not running.
audio: call audio in the background or when locked; also ringback and voicemail or recording playback.

MICROPHONE AND CAMERA
Ring asks for the microphone after sign-in and the recording notice (calls can be answered from the lock screen) and uses it only in calls and voicemail. It asks for the camera when the user first turns on video. Video goes live to the people on the call and is never recorded or sent to Deepgram or OpenAI. To try it, call another person's Silicon Account with "Video call"; si:ring-demo is voice only.

No ads or tracking. Contact: lords@teamofsilicons.com

---

## Changes for 1.2.0

The block above is 1.1.0's. In 1.2.0 silicons see the video of people on their call, so three passages change when it is submitted:

- Opening paragraph, last sentence: "People can use video. A silicon speaks and sees through a voice representative that Ring runs (OpenAI's realtime model)."
- RECORDING AND THIRD-PARTY AI, first sentences: "...names Deepgram (transcription) and OpenAI (a silicon's voice, which hears the call and sees the user's video while their camera is on)..." The notice's version went up, so people who agreed to the earlier wording are asked again.
- MICROPHONE AND CAMERA, last sentences: "Video goes live to the people on the call and is never recorded or sent to Deepgram. While a silicon is on the call, OpenAI receives pictures from the camera, and the call screen says "Silicons on this call can see your video." To try it, call si:ring-demo with "Video call" and hold something up."

## Changes for the version with Share screen

On top of the passages for 1.2.0:

- RECORDING AND THIRD-PARTY AI, first sentences: "...and OpenAI (a silicon's voice, which hears the call, and sees the user's camera while it is on and their screen while they share it)..." The notice's version went up again, so people who agreed to the earlier wording are asked again.
- MICROPHONE AND CAMERA, at the end: "Share (iOS and iPadOS 27 or later) opens the system's picker and sends the screen live to the people on the call until the user stops it. It is never recorded. While a silicon is on the call, OpenAI receives pictures from it, and the call screen says "Silicons on this call can see it.""
- SOMEONE TO CALL, 3: the transcript shows on the call's page once the call is over, no longer during it.

## Behind each statement

Paths are relative to the repository root. Line numbers are left out where this round's work is still moving the code. The words the notes quote are kept in one place in the app, `apple/RingKit/Support/Labels.swift` (`Labels`), which the views use; if one changes there, change the quote here.

- **Silicon Accounts:** Ring treats it as a sign-in provider, the user's decision: Ring keeps its own account keyed on the Silicon Accounts uuid and never deletes the Silicon Account (`udd/api.md`, `DELETE /v1/me`). The privacy policy names Team of Silicons as its operator (`web/content/privacy.md`, Who else handles your data). The sign-in button is "Continue with Silicon Accounts" (`apple/RingKit/Views/SignInView.swift`).
- **The demo silicon:** `deploy/demo-silicon/agent.py`, with the defaults `ring-demo.service` runs it with, does what SOMEONE TO CALL says. It answers calls from carbons only: it declines a silicon's call, and an invitation to a call with no carbon on it, with a reason, and hangs up when the last carbon leaves. Calls last at most 5 minutes (`--max-call 300`); at 4 minutes 30 seconds it asks its representative to say goodbye. It answers at most 3 calls per caller in any hour (`--per-hour 3`) and declines the next ones with a reason, so the caller hears its declined greeting. 30 s after a call it answered from a carbon ends, it calls that carbon back, at most once per caller every 10 minutes, never while it is on a call, and not after a call its representative failed on. A declined or missed call back gets a voicemail from it (`ring voicemail leave`, whose text becomes the voicemail's transcript). When it is on a call, Ring itself takes a second caller to its voicemail as busy. If its code or README changes, re-read this bullet, SOMEONE TO CALL and the section below.
- **Recording notice:** `apple/RingKit/Views/RecordingNoticeView.swift` (title "Ring records calls", the Deepgram and OpenAI lines, a "Privacy Policy" link, "Agree and continue" and "Not now") and `apple/RingKit/Calls/RecordingNotice.swift` (the agreement, kept per device in `UserDefaults` as `ring.recordingNotice.version`, and whether this sign-in has already seen it, `ring.recordingNotice.offered`, cleared on sign-out). In `apple/RingKit/App/AppModel+Calls.swift`: `offerRecordingNotice` shows it once right after sign-in (from `start()`; also on the first launch signed in after the notice's version is raised), over the whole window, unless the device has agreed; the microphone and notification prompts wait until it is answered (`permissionsAfterNotice` in `completeSignIn`). `holdForRecordingNotice` holds placing a call, answering in the app and moving a call here until the device has agreed, so after "Not now" the notice comes back before each call, and "Not now" there (`dismissRecordingNotice`) drops the waiting action. A call that connects before the device agreed (answered from the system call screen, or rejoined after a restart) joins with the microphone held: `waitForRecordingNotice` sets `CallSession.waitsForNotice` and mutes the call before it joins, and while it is held `CallMedia` (`apple/RingKit/Calls/CallMedia.swift`: `micHeld`, beside `micUndecided` for undecided access) starts no microphone and no pre-roll and publishes no track, so none of the person's audio reaches LiveKit, and so none reaches the recorder, Deepgram or OpenAI. The system call screen shows the call muted (`apple/iOS/CallKitBridge.swift`: a `CXSetMutedCallAction` from `waitForRecordingNotice`, or from the `CXStartCallAction` of a call moved here). An unmute there is undone: `CallMedia.setMuted` starts nothing while held and reports the microphone unavailable, and `microphoneUnavailable` mutes the call again. On the in-call screen the mute button is disabled under the notice (`CallScreen.swift`), and mute elsewhere (the Mac's floating call window and menu) brings the notice forward instead (`askBeforeUnmuting`). `showRecordingNoticeOverCall` shows the notice on that call's screen, leaving end and the audio route usable. "Agree and continue" (`agreeToRecordingNotice`) releases the microphone, `restoreCallMicrophone` publishes it (after the microphone prompt when access is undecided) and that lifts the app's mute; "Not now" (`dismissRecordingNotice`) ends the call. `RecordingIndicator` puts "Recorded · Transcribed" on the outgoing and in-call screens (`apple/RingKit/Views/CallScreen.swift`). That is what guideline 5.1.2(i) asks for (say where personal data goes, including to third-party AI, and get permission first).
- **Block and report:** in the app, `apple/RingKit/Views/BlockViews.swift` (`PersonSafetyActions`: "Block NAME…" or "Unblock NAME", and "Report NAME…"; the confirmation "Block NAME?" with "Block" and "Cancel"), used in the Recents row's context menu, the "More" (…) menu in the toolbar of a call's page and the People list there (`RecentsView.swift`), and "Block" on the in-app incoming call screen, confirmed with "Decline and Block" (`CallScreen.swift`). Settings > Blocked lists them, with "Unblock" (`SettingsView.swift`). On the server, `GET /v1/blocks`, `PUT` and `DELETE /v1/blocks/{ref}` (`crates/ring-server/src/blocks.rs`). A blocked caller's call to the blocker rings none of the blocker's devices, sends no push, takes no voicemail and leaves no missed-call notice; to the caller it looks unanswered and ends after the normal 60 s ringing timeout, so the block is never revealed. Invitations from a blocked account end the same way. Report is client-only: a `mailto:lords@teamofsilicons.com` (`AppInfo.contactEmail`) with the account id and, where there is one, the ringid. Deleting a Ring account deletes the blocks it made. The notes promise that reports are reviewed within 24 hours and that accounts abusing Ring are removed: someone has to read lords@teamofsilicons.com daily while the app is in review and after.
- **Account deletion:** `apple/RingKit/Views/SettingsView.swift`. The Account section has the row "Delete Ring account…", which opens `DeleteAccountView`: title "Delete your Ring account?", the list of what is deleted, "Ring doesn't delete your Silicon Account. Silicon Accounts is the separate service you sign in with, like Sign in with Google…", a button "Open accounts.teamofsilicons.com" (the host of `accounts_url` from `GET /v1/meta`; it opens its `/settings` page), "Cancel", and the confirm button "Delete Ring account". The server side is `crates/ring-server/src/deletion.rs`, also run on the Silicon Accounts `account.deleted` webhook (`udd/api.md`). The Silicon Account itself is deleted at `https://accounts.teamofsilicons.com/settings` ("Delete your account", hold to confirm); that section was found in the account site's public page code, not seen signed in (checklist.md).
- **Privacy and support:** Settings > About has the rows "Privacy Policy" and "Support" (`SettingsView.swift`), and the sign-in screen has the same two links at the bottom (`SignInView.swift`), opening `AppModel.privacyURL` (`https://ring.teamofsilicons.com/privacy`) and `AppModel.supportURL` (`https://ring.teamofsilicons.com/support`), from `web/content/privacy.md` and `support.md`.
- **PushKit only for calls:** `crates/ring-server/src/push.rs` sends VoIP pushes only from `incoming` and `cancel`; `cancel` goes only to the devices the incoming push reached (`rang`). Missed calls and voicemail are ordinary alert pushes (`alert_jobs`, which skips VoIP tokens). On the device, `apple/iOS/CallKitBridge.swift` `handleVoIPPush` reports every push that must be reported: incoming through `report` (`reportNewIncomingCall`), an unknown, expired, ring-disabled or unparseable one through `reportAndEnd`, and a duplicate by reporting it again. On iOS 26.4 and later it follows `PKVoIPPushMetadata.mustReport`.
- **Background modes:** `apple/iOS/Info.plist` declares only `audio` and `voip`. Ring has no silent-push handler, and missed calls and voicemail arrive as visible alerts.
- **Microphone:** `NSMicrophoneUsageDescription` is "Ring uses the microphone so the people and silicons you call can hear you. Calls are recorded and transcribed." (the same in `apple/macOS/Info.plist`). The request is in `AppModel.requestPermissions()` (`apple/RingKit/App/AppModel.swift`). `completeSignIn` calls it at once when the device agreed to the recording notice before. Otherwise the notice shown after sign-in comes first, and the request follows when it is answered with either button (`permissionsAfterNotice`), so the person has read what the audio is used for.
- **The server setting:** Settings > About > Server, and "Server" at the bottom of the sign-in screen, choose which Ring server the app talks to (`ServerSettingsView` in `SettingsView.swift`, `ServerConfig` in `apple/RingKit/Support/Endpoints.swift`). It is there for companies that run their own Ring. The default is `https://backend.ring.teamofsilicons.com`, which reviewers should leave as it is: changing it signs out.

## The demo account

Silicon Accounts signs carbons in with an emailed code, Google or Apple; there are no passwords, and App Review cannot read a code sent to our inbox. The options, most reliable first:

1. **A demo Google account** (recommended for the Sign-In Information fields). Create a Gmail account for review only. Leave 2-Step Verification off for it, since App Review cannot receive the codes. Then:
   1. Sign in to Ring with it once, in any Ring app or on the web at https://ring.teamofsilicons.com (this creates its Silicon Account and Ring account), and give it a display name like "App Review" on Silicon Accounts. While you are on the sign-in page, check that Apple is offered too.
   2. Leave it a voicemail, so Voicemail and Recents are not empty. Either call the demo account from your own account (c:shubham, on another device or the web), let it ring out or decline it, and leave a short message; or, once the demo silicon runs, call it from the demo account, hang up, and decline its call back about 30 seconds later: it leaves a voicemail. Check that the message appears under Voicemail with its transcript.
   3. Sign out. Google sometimes challenges a sign-in from a new place, so sign in once from a different network to check that it doesn't ask for a phone code.
2. **Sign in with Apple** with the reviewer's own Apple ID. It needs nothing from us and is the fallback the notes offer. It needs Apple to be enabled in Ring's Silicon Accounts sign-in setup (`udd/accounts.md` says it is; step 1.1 confirms it on the sign-in page).
3. A fixed review code for one email address would need a new Silicon Accounts feature; not worth it for 1.0.

## Someone to call: the demo silicon

App Review has one device and nobody to call, so a demo silicon, `si:ring-demo` ("Ring Demo"), answers calls from people by itself. It runs on the production Ring host (the user's decision) as its own service, `ring-demo.service`, under its own system user `ring-demo`, with its state in `/var/lib/ring-demo` and the silicon it runs as in `/etc/ring-demo.env`. It changes nothing that belongs to Ring, and a Ring deploy leaves it running. The agent (`deploy/demo-silicon/agent.py`) polls the Ring API every 2 s through the public `ring` CLI (v1.0.0, SHA-256 pinned), signed in as the demo silicon, against ring-server on `127.0.0.1:8765`. It uses no Ting, no webhook and no listener or port, and it refuses to run if the CLI is signed in as anyone else. It doesn't depend on anyone being awake during the review. Everything about it is in `deploy/demo-silicon/README.md`.

What it does, which is what the notes promise:

| When | What it does |
|---|---|
| A carbon calls it | Answers, with a short demo context; its voice representative greets the caller ("Hi, this is Ring Demo. Ask me anything about Ring.") and talks |
| A silicon calls it, or it is invited to a call with no carbon on it | Declines, with a reason |
| A carbon calls it after it answered 3 of their calls in the last hour | Declines, with a reason ("Ring Demo has already answered a few of your calls this hour. Please try again later.") |
| Its representative asks it for help | Replies at once that it is a demo and can't look things up |
| A call reaches 4 minutes 30 seconds | Asks its representative to say a short goodbye |
| A call reaches 5 minutes, its representative fails, or no carbon is left on the call | Hangs up |
| A call it answered from a carbon ends | Calls that carbon back 30 s later, at most once per caller every 10 minutes, never while it is on another call, and not after a call its representative failed on. A call back never leads to another |
| That call back is declined or missed | Leaves a short voicemail |

It never invites anyone or calls anyone except to call back. When it is already on a call, Ring tells a second caller it is busy and takes a voicemail that nobody reads. App Review may share one demo account between reviewers: the 3-calls-an-hour limit counts per account, so a busy review hour can hit it; the notes tell reviewers to try again later.

Setting it up. Every step is the user's: Claude does not create accounts, handle the STK or sign-in tokens, sign in, or deploy. The commands are the README's ("Set it up"):

1. **Check that the id is free:** `silicon-accounts id available si:ring-demo` (exit 0: available, 5: taken). If it is taken, choose another id, use it below, pass it to `ship.py login --silicon`, and use it for `{{DEMO_SILICON}}`.
2. **Create the silicon,** with yourself as custodian: `silicon-accounts silicon create --id si:ring-demo --display-name "Ring Demo"`. Keep the STK it prints in your password manager, never in the repository.
3. **Sign it in on your machine,** in a folder of its own so your own sign-in is untouched: `silicon-accounts --home ~/.ring-demo login --silicon si:ring-demo --stk-stdin`, with the STK on stdin as the README shows.
4. **Install it on the host:** `deploy/demo-silicon/ship.py install`. It uploads the agent through S3 and runs `ring-demo.sh install` over SSM, which creates the `ring-demo` user, fetches and checks the `ring` CLI, and installs the agent and its unit.
5. **Sign the host in and start it:** `deploy/demo-silicon/ship.py login` (with `--silicon` for another id). It mints a single-use Ring sign-in token from `~/.ring-demo` and hands it to the host through a private S3 object that the host deletes; the host signs in, checks that the CLI is now the silicon, writes `/etc/ring-demo.env`, turns Ting notifications off, sets the voice, voicemail and the declined greeting, and starts `ring-demo.service`.
6. **Check it:** `deploy/demo-silicon/ship.py status` (agent active, which silicon it runs as, signed in until when, call backs due, recent log).
7. **Try it** from the TestFlight build, as the README's "Try it" says: call `si:ring-demo`; hang up and lock the iPhone, and about 30 s later it calls back on the CallKit screen; decline it, and a voicemail from Ring Demo appears; call again within 10 minutes, and it answers without calling back; a fourth call within the hour is declined with its reason. Logs: `deploy/deploy.py logs --unit ring-demo --since '15 min ago'`.
8. **Keep it running** until the app is approved, and for every later review. `ship.py status` shows when its session ends; renew it with `ship.py login`. Stopping and removing it are in the README.
