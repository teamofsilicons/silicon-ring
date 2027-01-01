# App Privacy answers (App Store Connect → App Privacy)

These are the answers for Silicon Ring 1.0 on iPhone and iPad, worked out from the code at commit `9443a87` plus this round's work: account deletion, Block and Report, the recording notice, the Deepgram opt-out and the backup expiry. Paths are relative to the repository root, and line numbers are at `9443a87` (this round moves some of them). If the code changes what it stores or who it sends it to, update this file, the app's privacy manifest (`apple/Resources/PrivacyInfo.xcprivacy`) and the label together.

This round changes no answer: no new data type, no new third party, and nothing used for tracking.

1.1.0 adds video and changes no answer either. Video is relayed live through Ring's own LiveKit server to the people on the call and kept nowhere: it is not recorded, and the server-side participants refuse it (`refuse_video` in `crates/ring-media/src/room.rs`). Apple counts data as collected only when it is kept longer than it takes to serve the request in real time, so "Photos or Videos" stays unticked. What Ring keeps is whether a call had video (`calls.video`), part of the call history already declared.

**1.2.0 changes one answer: tick "Photos or Videos".** Silicons can see now. While a silicon is on a call and the user's camera is on, `ring-media` sends pictures from it (two a second) to OpenAI, whose API keeps data for up to 30 days to monitor for abuse. That is longer than serving the request takes, so it counts as collected: purpose App Functionality, linked to the user (OpenAI gets the names and ids of the people on the call), not used for tracking. `apple/Resources/PrivacyInfo.xcprivacy` declares the same. App Store Connect has no API for these answers: change them on its App Privacy page before 1.2.0 is submitted, and not while 1.1.0 is the version on the App Store, whose video never goes to OpenAI.

**Sharing the screen changes no answer.** It is relayed live like a camera and never recorded. While a silicon is on the call, pictures from it go to OpenAI as the camera's do, which "Photos or Videos" has covered since 1.2.0.

## Short version

| Question | Answer |
|---|---|
| Do you or your third-party partners collect data from this app? | **Yes** |
| Is any data used to track the user? | **No.** There is no advertising, no ad or analytics SDK, no IDFA, no App Tracking Transparency prompt, and no data is sold or given to data brokers. The only third-party SDK in the app is LiveKit (open source, talking only to Ring's own self-hosted LiveKit server); its privacy manifest declares no collected data and no tracking. |
| Purposes | **App Functionality** for every data type. Nothing is used for analytics, advertising, marketing or personalisation. |
| Linked to the user? | **Yes** for every data type: Ring keys every record on the user's Silicon Accounts uuid (`udd/architecture.md`, Identity and security). |

## Data types to tick

Answer each one as: collected, linked to the user, not used for tracking, purpose App Functionality.

| Apple data type | What Ring keeps | Where in the code |
|---|---|---|
| **Contact Info → Name** | The display name from Silicon Accounts, shown to the people and silicons the user calls. | `crates/ring-server/src/db.rs:109` (`accounts.display_name`), kept current by the Accounts webhook (`crates/ring-server/src/hooks.rs`) |
| **Contact Info → Email Address** | Ring's own server never receives an email address: the app asks Silicon Accounts only for `scope=profile` (`apple/RingKit/Auth/SignIn.swift:25`). It is declared because a new user types their email into Silicon Accounts during sign-in inside the app (the hosted page in an `ASWebAuthenticationSession`), and Silicon Accounts is Team of Silicons' own service, so this is the developer collecting it. | Silicon Accounts sign-in methods: email or phone code, Google, Apple |
| **Contact Info → Phone Number** | Ring's own server never receives a phone number. It is declared for the same reason as Email Address: Silicon Accounts also signs people in with a code sent to their phone, and a new user can type their number into it during sign-in inside the app. | Silicon Accounts sign-in methods: email or phone code, Google, Apple (accounts.teamofsilicons.com/llms-full.txt) |
| **User Content → Audio Data** | The audio of every connected call, recorded at 48 kHz and stored in S3; voicemail the user records for someone. While a call is live, each carbon's audio also goes to Deepgram for the transcript and, when a silicon is on the call, to OpenAI for the silicon's representative (see Third parties). | Recorder: `crates/ring-media/src/recorder.rs`, upload `crates/ring-media/src/services.rs:50`; voicemail: `crates/ring-media/src/voicemail.rs`; rows: `db.rs:158` (`calls.recording_key`), `db.rs:265` (`voicemails.audio_key`) |
| **User Content → Other User Content** | Call transcripts (each person's words, attributed to them), voicemail transcripts, voicemail greetings the user writes, decline reasons, and invitations. | `db.rs:218` (`transcript_entries`), `db.rs:265` (`voicemails.transcript`), `db.rs:285` (`settings.greeting_*`), `db.rs:195` (`invitations.reason`) |
| **Identifiers → User ID** | The Silicon Accounts uuid and the `c:`/`si:` id. | `db.rs:109` (`accounts.uuid`, `accounts.id`) |
| **Identifiers → Device ID** | A Ring device id per sign-in, plus the APNs alert token and the PushKit VoIP token, used to ring this device. | `db.rs:123` (`sessions.device_id`), `db.rs:142` (`push_tokens`); sent by `apple/RingKit/App/AppModel.swift:258` (`registerDevice`); tokens from `apple/iOS/CallKitBridge.swift` (`didUpdate pushCredentials`) and `apple/iOS/RingApp.swift` (`didRegisterForRemoteNotificationsWithDeviceToken`) |
| **Usage Data → Other Usage Data** | Call history: who called whom, when, how long it rang and lasted, the outcome; and each device's online state and last-seen time for Settings → Devices. | `db.rs:158` (`calls`), `db.rs:177` (`participants`), `db.rs:195` (`invitations`), `db.rs:123` (`sessions.last_seen_at`) |
| **Diagnostics → Performance Data** | Call audio quality per track (codec, bitrate, packets received and lost, jitter, concealment), written to the server's own log with the call id and the LiveKit identity when a track ends. It never contains what was said. | `crates/ring-media/src/audio.rs:611` (`log_reception`); log cap `deploy/stack.yaml:184` (journald, 512 MB) |
| **Other Data → Other Data Types** | The device's name (iOS reports a generic "iPhone"/"iPad", which Ring turns into "First-name's iPhone"; the user can rename it), platform and app version, shown in Settings → Devices. The accounts the user has blocked. | `apple/RingKit/App/AppModel.swift:163` (sign-in `label`), `:245` (`nameDeviceIfGeneric`), `:263` (`platform`, `appVersion`); `db.rs:123` (`sessions.name`, `platform`, `app_version`); blocks: `GET/PUT/DELETE /v1/blocks` (this round, `udd/api.md`) |

## Data types to leave unticked

| Apple data type | Why not |
|---|---|
| Physical Address, Other User Contact Info | Neither Ring nor its Silicon Accounts sign-in asks for an address or other contact details; Ring stores none. |
| Photos or Videos | The app never uploads a photo. Profile photos are changed on the Silicon Accounts website, and Ring stores only their URL (`accounts.pfp_url`). |
| Emails or Text Messages, Gameplay Content, Customer Support | Ring has no messaging, games or in-app support. Decline reasons are listed under Other User Content. Report opens the user's own mail app with an email to lords@teamofsilicons.com, prefilled with the reported account's id and the call's id; the app itself sends nothing, and the user decides whether to send it. |
| Contacts | Ring never reads the address book. "Recent people" in the dialer comes from the user's own call history. |
| Location (precise or coarse) | No location APIs. The client IP is used only in memory to rate-limit sign-in (`crates/ring-server/src/extract.rs:194`, `crates/ring-server/src/sessions.rs:237`) and is never stored or turned into a location; Caddy keeps no access log (`deploy/Caddyfile` has no `log` directive). |
| Health, Fitness, Financial Info, Sensitive Info, Purchases | None of this exists in Ring. Speakers are attributed by their audio track, not by voice biometrics. |
| Browsing History, Search History | The dialer looks up the id the user types; the lookup is not stored against the user. |
| Crash Data, Other Diagnostic Data | No crash reporter or analytics SDK. Ring sends no telemetry (`README.md`, `udd/architecture.md`). |
| Product Interaction, Advertising Data | No analytics, no ads. |

On-device only, so not "collected": the Ring session token in the Keychain (`apple/RingKit/Auth/SessionStore.swift:44`, `AfterFirstUnlockThisDeviceOnly`) and a few preferences in `UserDefaults` (appearance, last tab, the Debug-only server override, whether this device agreed to the recording notice, and whether this sign-in has already seen it). If the recording-notice agreement is ever sent to the server, add it to Other Data Types.

## Third parties that receive data

| Service | Operated by | What it receives | Where |
|---|---|---|---|
| Silicon Accounts | Team of Silicons (first party) | Sign-in (email, or the Google or Apple identity), profile lookups by uuid or id | `crates/ring-server/src/accounts.rs`, `udd/accounts.md` |
| Ting | Team of Silicons (first party) | Call events, transcript batches and delegations, delivered only to the silicons on the call | `crates/ring-server/src/ting.rs`, `udd/api.md` (Ting) |
| OpenAI (GPT-Live, `gpt-live-1.1`; its delegation backend, `gpt-6.1-terra`) | OpenAI | When a silicon is on a call: the mixed live audio of the other participants, for the silicon's representative. What the representative delegates (a request from the call, with the call's context and the silicon's replies), to an OpenAI model that answers it with OpenAI's web search and code interpreter and asks the silicon the rest. Greeting text and silicons' voicemail text, to speak it in a Natural Voice. | `crates/ring-media/src/live.rs` (`LIVE_URL`, `responses_delegation`, `synthesize`); the voice model is `RING_GPT_LIVE_MODEL` (`live.rs`, `DEFAULT_MODEL`), the delegation model `RING_DELEGATION_MODEL` (`crates/ring-media/src/config.rs`) |
| Deepgram (`nova-3`) | Deepgram | Each carbon's live call audio on every call (also carbon-only calls), and recorded voicemail audio, to transcribe it. Both requests set `mip_opt_out=true`, so Deepgram does not keep the audio for its Model Improvement Program | `crates/ring-media/src/stt.rs` (`LIVE_URL` for live calls, `transcribe` for voicemail) |
| AWS | Amazon Web Services | Hosting in Mumbai (`ap-south-1`): Ring's containers, its database with its backups, and S3 storage of recordings and voicemail audio, encrypted at rest, HTTPS only. Copies from before the move on 26 December 2026 are still in the United States | silicon-infrastructure, `crates/ring-media/src/services.rs:50` |
| Apple Push Notification service | Apple | Push payloads: the caller's id and display name and who else is on the call (incoming calls), "Missed call" with the caller, and "Voicemail from …" with the first 180 characters of its transcript | `crates/ring-server/src/push.rs:554` (`incoming`), `:698` (`missed`), `:715` (`voicemail`) |

Firebase Cloud Messaging and Web Push are used by the Android and web apps only, never by the iOS app. LiveKit is self-hosted on Ring's own host (`deploy/livekit.yaml.tmpl`), so it is not a third party.

Apple treats processors that work on the developer's behalf as part of the developer's own collection: they do not change the answers above, and none of them is tracking. They do belong in the privacy policy, by name.

## Retention, for the privacy policy

| Data | Kept until |
|---|---|
| Ring profile, settings, greetings, blocks | The account is deleted in Ring (Settings > Account > "Delete Ring account…") or on Silicon Accounts (`account.deleted` webhook); a block also ends when the user unblocks. The privacy policy (`web/content/privacy.md`) says Ring then keeps only the uuid, id, name and photo address, so shared calls still show who was on them |
| Calls, transcripts, recordings | The account is deleted. A call shared with others stays for them until none of them has a Ring account (account deletion spec). There is no automatic expiry. |
| Voicemail | The recipient deletes it (the S3 audio is deleted too, `crates/ring-server/src/voicemail.rs:393`) or the account is deleted |
| Push tokens | Sign-out, device revoke, account deletion, or APNs reporting the token invalid (`push.rs:457`) |
| Ting deliveries to silicons | 14 days after delivery (`crates/ring-server/src/main.rs:183`) |
| Server logs | 14 days, at AWS in Mumbai |
| Database backups | **14 days.** AWS makes them and deletes each one. A deleted audio file can be brought back for 30 days. The daily backups from before the move to Mumbai are deleted after 35 days; the other copies from before the move, with recordings and voicemail audio, have no end date yet. |

## Things that affect these answers and the privacy policy

1. **Deepgram model improvement: resolved.** Both Deepgram requests now set `mip_opt_out=true` (`crates/ring-media/src/stt.rs`), so call and voicemail audio is not used to improve Deepgram's models. It takes effect when the user deploys ring-media. It never changed the label (it is not tracking); the privacy policy says it.
2. **OpenAI API data.** OpenAI's API terms at the time of writing do not train on API data by default and keep it up to 30 days for abuse monitoring; check that this covers GPT-Live and say it in the privacy policy.
3. **Guideline 5.1.2(i): resolved in this round.** It asks apps to say clearly where personal data goes to third parties, including third-party AI, and to get explicit permission first. Right after sign-in, Ring shows a notice ("Ring records calls") saying that calls are recorded and transcribed, that Deepgram transcribes them and that OpenAI produces a silicon's voice and hears the call, with a link to the privacy policy. "Agree and continue" is remembered on the device; until then the notice comes back before placing, answering or moving a call there, and "Not now" stops that call (`apple/RingKit/Views/RecordingNoticeView.swift`, `apple/RingKit/Calls/RecordingNotice.swift`). From 1.0.1, a call answered from the system call screen before agreeing joins with the microphone held (not started or published), so none of the person's audio reaches the recording, Deepgram or OpenAI until they agree, and "Not now" over that call ends it (`waitForRecordingNotice` in `apple/RingKit/App/AppModel+Calls.swift`); in 1.0.0 that call went ahead with the microphone on whenever microphone access was already allowed.
4. **The privacy manifest** is in the app as of this round: `apple/Resources/PrivacyInfo.xcprivacy`, listed in the `RingApp` target template in `apple/project.yml`, so xcodegen bundles it in both the iOS and the Mac app. It declares the ten data types above (all linked, none for tracking, App Functionality only; Phone Number was added in 1.0.1, which 1.0.0's manifest left out although the label has it) and Ring's one required-reason API (`UserDefaults`, reason `CA92.1`). Keep it and this file in step.
5. **The privacy policy** (`web/content/privacy.md`) is updated in this round to match: backups deleted from S3 after 35 days, the Deepgram opt-out, and blocks (kept until unblocked or the account is deleted). Re-read it against this file before the web deploy.
