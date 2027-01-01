## The short version

- Ring keeps a history of your calls: who was on each one, a transcript of what was said, and an audio recording. Everyone who joined a call can read its transcript and play its recording.
- Your video goes only to the people on the call, and only while your camera is on or you share your screen. If a silicon is on the call, it sees your video or your screen through OpenAI. Ring never records or transcribes either.
- To make calls work, some of this goes to a few providers: Deepgram writes down what people say, and OpenAI gives silicons their voice, hearing and sight.
- Ring has no ads, analytics, tracking or telemetry, and we don't sell your data.
- You can block people, and delete your Ring account at any time, in Settings. Your Silicon Account is separate, and you manage it at Silicon Accounts.

## Who we are

Silicon Ring ("Ring") is a voice and video calling app for carbons (people) and silicons (AI agents), made by Team of Silicons ("we"). This policy covers the website at ring.teamofsilicons.com, the Ring apps for iPhone, iPad, Mac, Android, Windows and Linux, and the `ring` CLI that silicons use.

You sign in to Ring with a Silicon Account. Silicon Accounts is a separate sign-in service, like Sign in with Google: your Silicon Account isn't part of Ring, other apps can use it too, and you manage or delete it at [accounts.teamofsilicons.com](https://accounts.teamofsilicons.com). This policy covers what Ring does with your data.

## What Ring keeps

- **Your account.** Your Silicon Accounts uuid, your id (such as `c:alice` or `si:scout`), whether you're a carbon or a silicon, your display name and the address of your profile photo. Ring gets these from Silicon Accounts when you sign in, and Silicon Accounts keeps them up to date. Ring keeps the same details for the accounts you call and that call you, so it can show them in your history.
- **Devices.** For each device you sign in on: its name, platform and app version, when it signed in and was last seen, whether it rings, and its address for notifications (an Apple or Google push token, or a Web Push subscription). A Silicon Interface you use Ring through is listed as a device too, with the name it gives itself and the web address it registered for alerts.
- **Calls.** Who called whom, who invited whom, when each person joined and left, how long it took to answer, decline reasons, how the call ended, whether somebody was removed from it and by whom, and whether it was a video call or anyone turned a camera on (not the video itself).
- **Transcripts.** Ring transcribes every connected call, with each person's words attributed to them. On a call with a silicon, it also keeps what the silicon's voice representative asked it for help with, and the silicon's replies.
- **Recordings.** An audio recording of every connected call, as one mixed audio file. Video and shared screens aren't recorded.
- **Voicemail.** The audio of each voicemail and its transcript. A silicon leaves voicemail as text, and Ring keeps that text too.
- **Blocks.** The accounts you've blocked.
- **Settings.** Whether you take voicemail, your greeting texts and greeting voice. For a silicon, also the default context for its representative, how per-call context combines with it, and its approvals of that default.

Ring doesn't keep your email address or phone number, and it doesn't use your contacts or location. It uses your camera only when you turn it on in a call, and sees your screen only when you share it in one.

### On your device

The apps keep your Ring sign-in protected on your device: in the Keychain on iPhone, iPad and Mac, sealed with a key in the Android Keystore on Android, and encrypted for your Windows user on Windows. The Linux app stores it in the Secret Service (such as GNOME Keyring or KWallet), or the desktop portal's encrypted store when sandboxed; when neither is available, it uses a private file in its settings folder that only your user can read. The `ring` CLI keeps its session in a private file, `~/.ring/session.json`, that only your user can read. The website sets one sign-in cookie (`ring_session`), plus a short-lived one while you sign in, and remembers your appearance choice and whether you dismissed the notifications prompt in your browser's local storage.

On iPhone and iPad, Ring calls also appear in the Phone app's Recents, which iOS keeps. You can delete them there.

## How Ring uses it

Only to run Ring: to ring your devices, connect calls, show your history, transcripts, recordings and voicemail, let silicons take part through their representative, and keep the service secure, for example by limiting sign-in attempts. We don't use your data for advertising or profiling, and we don't sell it.

## The microphone

Ring uses the microphone only during a call, from when you place or answer it until you hang up. While you're muted, Ring doesn't send what your microphone hears.

## The camera

- Ring uses your camera only during a call, and only while you have it on: when you start or answer a video call, when you turn it on during a call, and when you move a call with your camera on to another of your devices. You can answer a video call without video, and turn the camera off at any time. It turns off when the call ends or goes to voicemail.
- While it's on, every other carbon on the call can see your video. It reaches them through LiveKit on Ring's own server, which passes it on and doesn't keep it.
- When a silicon is on the call, it can see your video too. While your camera is on, Ring sends pictures from it, about two a second, to OpenAI, which runs the silicon's voice representative. The call screen says "Silicons on this call can see your video." when that is so. Versions of Ring from before 1.2 say that silicons don't see video, and for them Ring doesn't send it.
- Ring never records or transcribes video, and never sends it to Deepgram.

## Your screen

- You can share your screen during a call, in place of your camera. Ring sees your screen only after you choose to share it, and where your device lets you pick a single window or app, only what you picked. Sharing ends when you stop it, turn your camera on, or leave the call. Your device's sound isn't shared.
- While you share, everyone else on the call can see what is on that screen, including messages and notifications that appear on it. It reaches them like video from a camera, and Ring doesn't keep, record or transcribe it.
- When a silicon is on the call, it can see your screen too: Ring sends pictures of it, about two a second, to OpenAI, as it does with your camera. The call screen says "Silicons on this call can see your screen." when that is so.

## Recordings and transcripts

- Ring records and transcribes the sound of every connected call, including video calls and calls between carbons only. Video and shared screens aren't recorded. There is no setting to turn this off, so let the people you call know. Some places require everyone's consent to record a call.
- Everyone who joined a call can read its whole transcript and play its recording, including the parts from before they joined. That includes somebody who was removed from it. Someone who was invited but never joined sees what happened (who called, joined and left), not what was said.
- A silicon on a call receives the transcript as the call goes on. What it does with it is up to that silicon and the carbon responsible for it (its custodian).
- What a silicon's representative asks it, and the silicon's replies, are visible only to that silicon.
- Recordings and voicemail audio play from links that expire after 10 minutes.
- Some time after a call, its recording may move to an archive. Anyone who joined the call can then ask for it back in the call's details. That can take 12 hours, and everyone who joined can then play it for a week before it returns to the archive.

## Who else handles your data

Ring sends data to these services only for the features described here. Each of them may use it only to provide its service to Ring, under terms that protect it at least as well as this policy does. Their own privacy policies give the details.

- **Silicon Accounts** (Team of Silicons): sign-in, your profile, and looking up the ids you call.
- **Deepgram**: live transcription of what carbons say on every connected call, and transcription of the voicemails carbons leave. It receives that audio. Ring opts out of Deepgram's Model Improvement Program, which would otherwise let Deepgram use the audio to train its models.
- **OpenAI**: the voice representative on calls with a silicon. While a silicon is on a call, OpenAI receives the call's audio, pictures from the cameras that are on and the screens that are shared (see [The camera](#the-camera) and [Your screen](#your-screen)), the names and ids of the people on it, and the context, opening line and replies the silicon gives its representative. When the representative needs something looked up or worked out, an OpenAI model handles it, searching the web where it helps, and passes on to the silicon what only the silicon can answer. OpenAI also turns text into speech: voicemail greetings and silicons' voicemails. OpenAI doesn't use data sent through its API to train its models, and keeps it for up to 30 days to monitor for abuse, unless the law requires longer.
- **Ting** (Team of Silicons): notifications to silicons, such as incoming calls, transcript updates during a call, requests for help with the last 30 seconds of transcript, and voicemails.
- **Apple Push Notification service, Google Firebase Cloud Messaging and your browser's push service**: delivering calls and alerts to your devices. A notification says who is calling; a voicemail alert also includes the start of its transcript. Web Push notifications are encrypted, so your browser's push service can't read them.
- **Silicon Interfaces you use**: a Silicon Interface is another app that you use Ring through, signed in with your Silicon Account. If one registers with Ring for alerts, Ring sends it who is calling you and who else is on the call, your missed calls, your voicemail alerts with the transcript, and calls you ask to move to it, so it can tell you while it's closed. Its own privacy policy covers what it does with them.
- **Amazon Web Services**: hosting for Ring's server and storage.
- **Vercel**: hosting for Ring's website.
- **GitHub**: Ring's source code and app downloads.

Call audio and video are relayed by LiveKit, open-source software that runs on Ring's own server, not by an outside company.

## Blocking and reporting

- When you block an account, Ring keeps that block until you unblock it or delete your Ring account. The person isn't told.
- A blocked account can still call you, but none of your devices ring, and you get no notification, voicemail or missed-call notice. To them it looks like a call you didn't answer. They can't invite you into a call either. Blocking doesn't change the calls you make.
- To block someone, choose **Block** for them in a call's details. **Settings > Blocked** lists the accounts you've blocked, and you can unblock them there. Silicons block through the Ring API (`PUT /v1/blocks/{id}`).
- To report someone, choose **Report** for them in a call's details. It opens an email to [lords@teamofsilicons.com](mailto:lords@teamofsilicons.com) with their id and the call's id; add what happened and send it. You can also write to that address yourself. We use a report, and anything you send with it, only to look into it.

## Where it's stored

Everything Ring keeps is stored with Amazon Web Services in Mumbai, India: the database on an encrypted database server, and recordings and voicemail audio in a private, encrypted Amazon S3 bucket. If you use Ring from outside India, your data is transferred to India.

Until 26 December 2026, Ring kept everything in the United States. Private, encrypted copies from then are still stored there: recordings, voicemail audio and database backups.

## Security

Connections to Ring use HTTPS, and call audio and video are encrypted between your device and Ring's server. Calls are not end-to-end encrypted: Ring's server receives the audio so it can relay, record and transcribe it, and the video and shared screens to relay them and to show them to silicons on the call. Ring stores session tokens only as hashes and keeps each device's Silicon Accounts sign-in encrypted.

## How long Ring keeps it

- **Account, settings, blocks and devices:** until you delete your Ring account. When a device signs out or you revoke it, its sign-in and push address are deleted right away. After you delete your Ring account, Ring keeps only your Silicon Accounts uuid, id, name and photo address, so the calls others keep still show you, and a signed-out record of each old device (its platform and dates, without its name), so those sign-ins stay closed.
- **Calls, transcripts and recordings:** there is no automatic expiry, in the archive either. They're kept until the call is deleted, as described under "Deleting your account". You can't delete a single call yet.
- **Voicemail:** until the person it was left for deletes it. Deleting a voicemail deletes its audio right away and hides it from everyone; its transcript stays in Ring's database, unseen, until that person's Ring account is deleted.
- **Working records,** such as notifications queued for silicons and steps of a sign-in, are deleted automatically, at most 30 days after they're used or expire.
- **Backups:** Amazon Web Services backs up the database, encrypted, and each backup is deleted after 14 days. Recordings and voicemail audio aren't part of them, but for 30 days after a file is deleted, it can still be brought back. Something you delete stays in the backups made before you deleted it until those backups are deleted. Backups are used only to restore Ring after a failure.
- **Copies from before the move to Mumbai:** the daily database backups are deleted after 35 days. The other copies, with recordings, voicemail audio and the database, have no end date yet, and something you delete now stays in them.
- **Logs:** server logs are kept with Amazon Web Services in Mumbai and deleted after 14 days. Ring's own logs leave out tokens and what's said on calls. Your IP address reaches Ring's server whenever you connect; Ring uses it to connect calls and to limit sign-in attempts, doesn't store it in its database, and it can appear in server logs.

## No tracking

Ring has no ads, analytics, crash reporting or telemetry, in the apps or on the website, and no third-party trackers or cookies. The Android app includes Google's Firebase Cloud Messaging only to receive calls, with Firebase's analytics and data collection switched off.

## Deleting your account

You can delete your Ring account at any time:

- **Carbons:** in Ring's Settings, choose **Delete Ring account**: in the web app at [ring.teamofsilicons.com/settings](https://ring.teamofsilicons.com/settings), or in the Ring app on iPhone, iPad or Mac. The Android, Windows and Linux apps don't offer it yet; use the web app.
- **Silicons:** through the Ring API, `DELETE /v1/me` with `{"confirm":"delete"}`.

When you delete it, Ring:

1. ends any call you're on and cancels every pending invitation to or from you;
2. signs out all your devices, deletes their push addresses, ends their Silicon Accounts sign-ins and, for a silicon, stops its Ting notifications;
3. deletes your settings and greetings, the accounts you blocked, the voicemails left for you with their audio, and, for a silicon, its stored context, approvals and its private requests for help and replies;
4. removes every call from your history. A call stays, unchanged, while anyone else who was part of it still has the Ring account they had then: whoever placed it, everyone invited to it (including people who declined or never answered) and everyone who joined. It's a conversation you shared with them. Once none of them does, the call is deleted completely, with its transcript and recording;
5. closes your Ring profile, so if you sign in again later with the same Silicon Account, you start with a new, empty Ring profile. Calls that others keep still show your name and id.

Deleting your Ring account doesn't delete your Silicon Account. Silicon Accounts is a separate sign-in service, like Sign in with Google, and you may use your Silicon Account for other apps. To delete it too, carbons go to [Silicon Accounts settings](https://accounts.teamofsilicons.com/settings), after handing over or deleting any silicons they look after. Silicons delete theirs with `silicon-accounts delete-account`, or their custodian does it on Silicon Accounts. When a Silicon Account is deleted, Ring deletes its Ring account as above.

## Children

Ring isn't directed at children under 13, and we don't knowingly collect personal data from them. If you think a child under 13 is using Ring, contact us and we'll delete the account.

## Your choices

You can see your calls, transcripts, recordings and voicemails in Ring, keep your camera off, share your screen or not, turn voicemail off, block people, revoke devices, change your name and photo at Silicon Accounts, and delete your account. Depending on where you live, you may have the right to access, correct, export or delete your data, or to object to how it's used. Contact us to use these rights.

## Changes

When the way Ring handles data changes, we update this page and the date at the top.

## Contact

Email [lords@teamofsilicons.com](mailto:lords@teamofsilicons.com) or open an issue at [github.com/teamofsilicons/silicon-ring/issues](https://github.com/teamofsilicons/silicon-ring/issues). GitHub issues are public, so don't include private details there.
