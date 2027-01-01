import AVFoundation
import Foundation
#if os(iOS)
import UIKit
#endif

/// Call flows. User actions route through the platform call system when it owns the call
/// (CallKit); the `perform…` methods do the actual work and are what the system calls back.
extension AppModel {
    // MARK: Outgoing

    func placeCall(to ref: String, video: Bool = false) {
        let target = ref.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !target.isEmpty, let myUUID else { return }
        if let current = activeCall, current.isLive {
            show("You're already on a call.", style: .error)
            return
        }
        if holdForRecordingNotice(.place(target, video: video)) { return }
        Task {
            do {
                let created = try await api.createCall(to: target, video: video)
                let session = CallSession(
                    ringid: created.call.ringid, localUUID: UUID(), role: .outgoing, myUUID: myUUID,
                    call: created.call, invitationID: created.invitation.invitationID)
                session.cameraOn = video
                activeCall = session
                remember(created.call)
                callSystem?.began(session)
                updateRingback()
                if session.phase == .ended {
                    finish(session, cause: .unanswered)
                    return
                }
                if let grant = created.media {
                    await join(session, grant: grant)
                }
            } catch {
                handle(error)
            }
        }
    }

    // MARK: Incoming

    func present(_ ring: IncomingRing) {
        if var known = rings[ring.invitationID] {
            if known.call == nil, let call = ring.call {
                known.call = call
                known.video = ring.video
                known.alreadyOnCall = ring.alreadyOnCall
                rings[ring.invitationID] = known
            }
            return
        }
        if activeCall?.ringid == ring.ringid { return }
        if currentDevice?.ringEnabled == false { return }
        rings[ring.invitationID] = ring
        scheduleExpiry(for: ring)
        prepareStandby(for: ring)
        #if DEBUG
        DevHooks.ringPresented(ring, model: self)
        #endif
        let handledBySystem = callSystem?.ring(ring) ?? false
        if !handledBySystem {
            inAppRingIDs.append(ring.invitationID)
            if activeCall?.isLive != true { Tones.shared.startRingtone() }
        }
    }

    /// A ring the system UI already reported (an iOS VoIP push); remember it without ringing again.
    func adoptSystemRing(_ ring: IncomingRing) {
        guard rings[ring.invitationID] == nil else { return }
        rings[ring.invitationID] = ring
        scheduleExpiry(for: ring)
        prepareStandby(for: ring)
        #if DEBUG
        DevHooks.ringPresented(ring, model: self)
        #endif
    }

    /// The system call UI took over a ring the app was showing itself (a VoIP push that had to be
    /// reported while the in-app incoming screen was up), so only one of them rings.
    func ringMovedToSystem(_ invitationID: String) {
        guard inAppRingIDs.contains(invitationID) else { return }
        inAppRingIDs.removeAll { $0 == invitationID }
        stopRingtoneIfIdle()
    }

    func stopRing(_ ring: IncomingRing, cause: CallEndCause) {
        rings[ring.invitationID] = nil
        cancelExpiry(ring.invitationID)
        inAppRingIDs.removeAll { $0 == ring.invitationID }
        stopRingtoneIfIdle()
        callSystem?.stopRinging(ring, cause: cause)
        Task { await media.dropStandby(ring.ringid) }
    }

    /// Pre-connects silently while `ring` is ringing so Answer unlocks immediately.
    private func prepareStandby(for ring: IncomingRing) {
        guard activeCall?.isLive != true, !needsRecordingNotice else { return }
        if let features = meta?.features, !features.contains("standby") { return }
        let ringid = ring.ringid
        let invitationID = ring.invitationID
        Task {
            guard let result = try? await api.standby(ringid, invitationID: invitationID),
                  let grant = result.media,
                  rings[invitationID] != nil,
                  activeCall?.isLive != true else { return }
            media.prepareStandby(ringid: ringid, grant: grant)
        }
    }

    /// Stops the ringtone once nothing rings here any more: no in-app ring, and no pending ring the
    /// platform still shows itself.
    func stopRingtoneIfIdle() {
        if inAppRing == nil, callSystem?.keepsRinging != true { Tones.shared.stopRingtone() }
    }

    func ring(forCallUUID uuid: UUID) -> IncomingRing? {
        rings.values.first { $0.callUUID == uuid }
    }

    /// Moves an in-app ring to the system UI (the app went to the background while ringing).
    func handOffInAppRingsToSystem() {
        let ids = inAppRingIDs
        guard !ids.isEmpty else { return }
        inAppRingIDs = []
        Tones.shared.stopRingtone()
        for id in ids {
            guard let ring = rings[id] else { continue }
            if callSystem?.ring(ring) != true { inAppRingIDs.append(id) }
        }
    }

    /// Answering a video call turns the camera on, unless it is answered without video.
    func answer(_ ring: IncomingRing, withoutVideo: Bool = false) {
        DevLog.log("answer requested \(ring.ringid)")
        var ring = ring
        ring.withoutVideo = withoutVideo
        // CallKit and the recording notice answer the ring kept here.
        if rings[ring.invitationID] != nil { rings[ring.invitationID] = ring }
        if holdForRecordingNotice(.answer(ring)) { return }
        if callSystem?.answer(ring) == true { return }
        Task {
            if await performAnswer(ring), let session = activeCall {
                callSystem?.began(session)
                callSystem?.connected(session)
            }
        }
    }

    /// Accepts on the server and joins the room. Returns whether this device now carries the call.
    @discardableResult
    func performAnswer(_ ring: IncomingRing) async -> Bool {
        DevLog.log("answer \(ring.ringid) inv=\(ring.invitationID)")
        guard let myUUID else { return false }
        rings[ring.invitationID] = nil
        cancelExpiry(ring.invitationID)
        inAppRingIDs.removeAll { $0 == ring.invitationID }
        stopRingtoneIfIdle()
        if let current = activeCall, current.isLive, current.ringid != ring.ringid {
            await performHangUp(current)
        }
        do {
            let accepted = try await api.accept(ring.ringid, invitationID: ring.invitationID)
            guard let grant = accepted.media else {
                show("Ring couldn't connect this device to the call.", style: .error)
                callSystem?.stopRinging(ring, cause: .failed)
                return false
            }
            let session = CallSession(
                ringid: ring.ringid, localUUID: ring.callUUID, role: .incoming, myUUID: myUUID,
                call: accepted.call, invitationID: ring.invitationID)
            session.siliconsSee = grant.siliconVideo == true
            session.cameraOn = ring.video && !ring.withoutVideo
            activeCall = session
            remember(accepted.call)
            // Answered from the system call screen before this device agreed: the call connects
            // with the microphone off.
            waitForRecordingNotice(session)
            Task { await join(session, grant: grant) }
            return true
        } catch {
            await media.dropStandby(ring.ringid)
            if let error = error as? RingError, error.code == "invitation_not_ringing" || error.code == "invitation_expired" {
                show("That call is no longer ringing.", style: .error)
            } else {
                handle(error)
            }
            callSystem?.stopRinging(ring, cause: .failed)
            return false
        }
    }

    func decline(_ ring: IncomingRing, reason: String?) {
        stopRing(ring, cause: .remoteEnded)
        Task {
            do {
                try await api.decline(ring.ringid, invitationID: ring.invitationID, reason: reason)
            } catch {
                handle(error)
            }
        }
    }

    /// Declines a ring and blocks the caller.
    func declineAndBlock(_ ring: IncomingRing) {
        stopRing(ring, cause: .remoteEnded)
        Task {
            // Block first, so declining doesn't offer the caller voicemail.
            let blocked = await block(ring.from, announce: false)
            do {
                try await api.decline(ring.ringid, invitationID: ring.invitationID, reason: nil)
            } catch {
                // The block may already have ended the ring.
                handle(error, silently: true)
            }
            if blocked { show("You blocked \(ring.from.label).") }
        }
    }

    /// Stops ringing on every device of this account without declining.
    func silence(_ ring: IncomingRing) {
        stopRing(ring, cause: .declinedElsewhere)
        Task {
            do {
                try await api.silence(ring.ringid, invitationID: ring.invitationID)
            } catch {
                handle(error, silently: true)
            }
        }
    }

    // MARK: During a call

    func hangUp() {
        guard let session = activeCall else { return }
        guard session.isLive else {
            dismissCall(session)
            return
        }
        if callSystem?.requestHangUp(session) == true { return }
        Task { await performHangUp(session) }
    }

    func performHangUp(_ session: CallSession, cause: CallEndCause = .remoteEnded) async {
        DevLog.log("hang up \(session.ringid) cause=\(cause)")
        guard session.isLive else { return }
        // A no-op when the system UI itself performed the hang-up.
        callSystem?.ended(session, cause: cause)
        session.phase = .ended
        session.endedAt = Date()
        if session.endSummary == nil {
            session.endSummary = session.call.state == .voicemail && session.role == .outgoing ? "Message sent" : "Call ended"
        }
        Tones.shared.stopRingback()
        Tones.shared.play(.ended)
        await media.disconnect()
        scheduleDismissal(session)
        do {
            let call = try await api.leave(session.ringid)
            session.call = call
            remember(call)
        } catch {
            handle(error, silently: true)
        }
        scheduleRecentsRefresh()
    }

    func toggleMute() {
        guard let session = activeCall, session.isLive else { return }
        if session.waitsForNotice {
            askBeforeUnmuting(session)
            return
        }
        let muted = !session.muted
        if callSystem?.requestMute(session, muted: muted) == true { return }
        Task { await applyMute(muted) }
    }

    func applyMute(_ muted: Bool) async {
        guard let session = activeCall else { return }
        session.muted = muted
        if !muted { session.mutedForMicrophone = false }
        await media.setMuted(muted)
    }

    /// The microphone could not start for lack of access (true), or has started since (false). The
    /// call shows muted meanwhile, on the system call screen too, so nobody thinks they are heard.
    func microphoneUnavailable(_ unavailable: Bool) {
        guard let session = activeCall, session.isLive else { return }
        if unavailable {
            explainMicrophoneDenied()
            // The person's own mute stays theirs.
            guard !session.muted else { return }
            session.mutedForMicrophone = true
        } else {
            guard session.mutedForMicrophone else { return }
            session.mutedForMicrophone = false
        }
        if callSystem?.requestMute(session, muted: unavailable) != true { Task { await applyMute(unavailable) } }
    }

    func invite(_ ref: String) async -> Bool {
        guard let session = activeCall, session.isLive else { return false }
        do {
            let invited = try await api.invite(session.ringid, to: ref)
            session.apply(invited.call)
            show("Calling \(invited.invitation.to.label)…")
            return true
        } catch {
            handle(error)
            return false
        }
    }

    /// Takes somebody off the call, or stops it ringing for them.
    func remove(_ account: Account) async {
        guard let session = activeCall, session.isLive else { return }
        let ringing = session.call.ringingPeople.contains { $0.uuid == account.uuid }
        do {
            callChanged(try await api.remove(session.ringid, account.uuid))
            show(ringing ? "Stopped ringing \(account.label)." : "You removed \(account.label) from the call.")
        } catch {
            handle(error)
        }
    }

    // MARK: Joining

    /// A call that goes on without this account, and that it can come onto: it missed it, declined
    /// it or left.
    func canJoin(_ call: Call) -> Bool {
        guard let myUUID, meta?.hasJoin == true, call.canJoin(me: myUUID) else { return false }
        if let current = activeCall, current.isLive, current.ringid == call.ringid { return false }
        // Still ringing here: answering is how to join it.
        return !rings.values.contains { $0.ringid == call.ringid }
    }

    /// Comes onto a call that goes on without this account.
    func joinCall(_ call: Call) {
        guard let myUUID, joiningCall == nil else { return }
        if let current = activeCall, current.isLive {
            show("You're already on a call.", style: .error)
            return
        }
        if holdForRecordingNotice(.join(call)) { return }
        joiningCall = call.ringid
        Task {
            defer { joiningCall = nil }
            do {
                let joined = try await api.join(call.ringid)
                guard let grant = joined.media else {
                    show("Ring couldn't connect this device to the call.", style: .error)
                    return
                }
                // Answered something else while the server answered.
                if let current = activeCall, current.isLive { await performHangUp(current) }
                let session = CallSession(
                    ringid: call.ringid, localUUID: UUID(), role: .handoff, myUUID: myUUID, call: joined.call, invitationID: nil)
                activeCall = session
                remember(joined.call)
                callSystem?.began(session)
                callSystem?.connected(session)
                // Not awaited: Join can be used again once this call is over.
                Task { await join(session, grant: grant) }
            } catch {
                handle(error)
            }
        }
    }

    // MARK: Handoff

    /// A call this account is on, carried by another of its devices.
    var callOnOtherDevice: (call: Call, device: DeviceRef)? {
        for call in liveCalls.values where call.state == .active {
            if let device = otherDevice(carrying: call) { return (call, device) }
        }
        return nil
    }

    /// The other device of this account that carries `call`, while it is on, or still rings for
    /// someone, and is not here.
    func otherDevice(carrying call: Call) -> DeviceRef? {
        guard let myUUID, let myDeviceID, call.state == .active || call.state == .ringing, activeCall?.ringid != call.ringid,
              let me = call.participant(uuid: myUUID), me.state == .joined,
              let device = me.device, device.deviceID != myDeviceID else { return nil }
        return device
    }

    /// "Switch to this iPhone": the person moves their call here.
    func switchHere(_ call: Call) {
        if holdForRecordingNotice(.switchHere(call)) { return }
        moveCallHere(call)
    }

    /// Carries a call this account is on from here on.
    func moveCallHere(_ call: Call) {
        guard let myUUID else { return }
        Task {
            if let current = activeCall, current.isLive, current.ringid != call.ringid {
                await performHangUp(current)
            }
            do {
                let moved = try await api.media(call.ringid)
                guard let grant = moved.media else { return }
                // A call that still rings for the other person stays an outgoing call here.
                let ringing = moved.call.state == .ringing
                let session = CallSession(
                    ringid: call.ringid, localUUID: UUID(), role: ringing ? .outgoing : .handoff, myUUID: myUUID,
                    call: moved.call, invitationID: nil)
                // The device it came from had the microphone and camera like this.
                session.muted = moved.handoff?.muted == true
                session.cameraOn = moved.handoff?.camera == true
                activeCall = session
                remember(moved.call)
                offerEnded(ringid: call.ringid)
                movedNotice = nil
                // Rejoining a call this device carried before a restart, from before it agreed.
                waitForRecordingNotice(session)
                callSystem?.began(session)
                if ringing { updateRingback() } else { callSystem?.connected(session) }
                await join(session, grant: grant)
            } catch {
                handle(error)
            }
        }
    }

    // MARK: Media

    func join(_ session: CallSession, grant: MediaGrant) async {
        session.siliconsSee = grant.siliconVideo == true
        #if os(iOS)
        // CallKit enables LiveKit's input only once access is decided; ask while the prompt can show,
        // after the recording notice, which says what the microphone is for (restoreCallMicrophone
        // asks when it closes).
        if AVAudioApplication.shared.recordPermission == .undetermined,
           UIApplication.shared.applicationState == .active, recordingNotice == nil {
            _ = await AVAudioApplication.requestRecordPermission()
        }
        #endif
        explainMicrophoneDenied()
        DevLog.log("join \(session.ringid) audioActive=\(audioActive) mic=\(AVAudioApplication.shared.recordPermission.rawValue)")
        do {
            try await media.connect(grant, muted: session.muted, held: session.waitsForNotice, ringid: session.ringid)
            DevLog.log("joined \(session.ringid)")
            guard activeCall === session, session.isLive else {
                await media.disconnect()
                return
            }
            #if DEBUG
            DevHooks.joined(session, model: self)
            #endif
            // Not awaited: the system may be asking for the camera.
            Task { await restoreCallCamera() }
        } catch {
            DevLog.log("join failed \(session.ringid): \(error)")
            // Another join took over the room (CallMedia.connect): not a failure of this call.
            if error is CancellationError { return }
            guard activeCall === session, session.isLive else { return }
            show("Ring couldn't connect the call audio.", style: .error)
            await performHangUp(session, cause: .failed)
        }
    }

    /// A call that went ahead without the microphone (no access yet when it connected, for example
    /// answered on the lock screen): ask for access while the app is on screen, then publish it.
    func restoreCallMicrophone() async {
        guard let session = activeCall, session.isLive else { return }
        #if os(iOS)
        if AVAudioApplication.shared.recordPermission == .undetermined {
            // The recording notice says what the microphone is for, so the prompt follows it.
            guard UIApplication.shared.applicationState == .active, recordingNotice == nil else { return }
            _ = await AVAudioApplication.requestRecordPermission()
        }
        #endif
        guard AVAudioApplication.shared.recordPermission == .granted else {
            explainMicrophoneDenied()
            return
        }
        await media.retryMicrophone()
    }

    private static let microphoneDenied = "Ring can't use the microphone, so the call can't hear you. Allow it in Settings."

    /// Says why the call can't hear the person, when microphone access was denied; once at a time.
    func explainMicrophoneDenied() {
        guard AVAudioApplication.shared.recordPermission == .denied, notice?.message != Self.microphoneDenied else { return }
        show(Self.microphoneDenied, style: .error)
    }

    /// LiveKit gave up on the room; rejoin within the server's grace period if the call is still on.
    func mediaLost() {
        DevLog.log("media lost \(activeCall?.ringid ?? "-")")
        guard let session = activeCall, session.isLive, session.phase != .ended else { return }
        Task {
            // The room also drops when the call ends or moves to another device (the server removes
            // this participant); asking for media then would end the call or pull it back here.
            if let call = try? await api.call(session.ringid) {
                callChanged(call)
                guard activeCall === session, session.isLive else { return }
                if let mine = call.participant(uuid: session.myUUID), mine.state == .joined,
                   let device = mine.device, device.deviceID != myDeviceID {
                    handoffOccurred(ringid: call.ringid, deviceID: device.deviceID, device: device)
                    return
                }
            }
            do {
                let rejoined = try await api.media(session.ringid)
                session.apply(rejoined.call)
                if let grant = rejoined.media, session.isLive {
                    await join(session, grant: grant)
                }
            } catch {
                guard activeCall === session, session.isLive else { return }
                await performHangUp(session, cause: .failed)
            }
        }
    }

    // MARK: State changes from the server

    func callChanged(_ call: Call) {
        remember(call)
        #if DEBUG
        DevHooks.callChanged(model: self)
        #endif

        // An offer of a call that is over, or that this account has left.
        if offeredCall?.ringid == call.ringid, call.state.isLive != true || myUUID.flatMap(call.participant(uuid:))?.state == .left {
            offerEnded(ringid: call.ringid)
        }

        // Ringing that this device shows but the server no longer considers ringing.
        for ring in rings.values where ring.ringid == call.ringid {
            if let invitation = call.invitations.first(where: { $0.invitationID == ring.invitationID }), invitation.state != .ringing || invitation.silenced {
                stopRing(ring, cause: Self.cause(for: invitation.state))
            } else if call.state == .ended {
                stopRing(ring, cause: .remoteEnded)
            }
        }

        guard let session = activeCall, session.ringid == call.ringid, session.isLive else { return }
        let before = session.phase
        session.apply(call)
        // Voicemail takes sound only, and a silicon left alone on the call may see nothing.
        if session.cameraOn, !session.canUseCamera { setCamera(false) }
        if session.isSharing, !session.canUseCamera { Task { await media.stopSharing() } }
        if let myUUID, let mine = call.participant(uuid: myUUID), session.phase != .ended {
            if let device = mine.device, mine.state == .joined, device.deviceID != myDeviceID,
               Date().timeIntervalSince(session.startedAt) > 3 {
                // The audio moved to another of this account's devices (in case call.handoff was missed).
                handoffOccurred(ringid: call.ringid, deviceID: device.deviceID, device: device)
                return
            }
            if mine.state == .left {
                // This account left: another device hung up, or the server removed it.
                session.phase = .ended
                session.endedAt = Date()
                session.endSummary = mine.removed == true ? "Removed from the call" : "Call ended"
            }
        }
        if before != .active && session.phase == .active {
            Tones.shared.play(.connected)
            callSystem?.connected(session)
        }
        updateRingback()
        if session.phase == .ended {
            finish(session, cause: .remoteEnded)
        }
    }

    /// The server moved this account's audio to another device ("Moved to Pixel 8").
    func handoffOccurred(ringid: String, deviceID: String, device: DeviceRef? = nil) {
        // Whichever device took the call, an offer of it is over.
        if offeredCall?.ringid == ringid { offerEnded(ringid: ringid) }
        if sentOffer?.ringid == ringid { sentOffer = nil }
        guard let session = activeCall, session.ringid == ringid, deviceID != myDeviceID, session.isLive else { return }
        let known = session.call.participant(uuid: session.myUUID)?.device
        let target = device ?? (known?.deviceID == deviceID ? known : nil) ?? DeviceRef(deviceID: deviceID)
        let notice = "Moved to \(deviceLabel(target))"
        session.phase = .ended
        session.endedAt = Date()
        session.endSummary = notice
        movedNotice = notice
        Tones.shared.stopRingback()
        Task { await media.disconnect() }
        callSystem?.ended(session, cause: .answeredElsewhere)
        scheduleDismissal(session, after: 1.2)
        Task {
            try? await Task.sleep(for: .seconds(8))
            if movedNotice == notice { movedNotice = nil }
        }
    }

    /// What to call one of this account's devices: its name ("Pixel 8"), from the reference or the
    /// device list, and only failing that a platform word.
    func deviceLabel(_ device: DeviceRef) -> String {
        let listed = devices.first { $0.deviceID == device.deviceID }
        return DeviceName.label(app: device.app ?? listed?.app, name: device.name ?? listed?.name, platform: device.platform ?? listed?.platform)
            ?? "another device"
    }

    // MARK: Recents

    /// Records the latest copy of a call: in the live calls while it is on, and in Recents always,
    /// so a call shows there from its first event rather than only once it has ended.
    func remember(_ call: Call) {
        liveCalls[call.ringid] = call.state.isLive ? call : nil
        if let index = recents.firstIndex(where: { $0.ringid == call.ringid }) {
            recents[index] = call
        } else {
            // Newest first; a call older than everything loaded waits for its page.
            let index = recents.firstIndex { $0.createdAt < call.createdAt } ?? recents.endIndex
            if index < recents.endIndex || recentsCursor == nil { recents.insert(call, at: index) }
        }
    }

    /// Tears down a call that ended remotely.
    func finish(_ session: CallSession, cause: CallEndCause) {
        DevLog.log("finish \(session.ringid) cause=\(cause)")
        Tones.shared.stopRingback()
        Tones.shared.play(.ended)
        Task { await media.disconnect() }
        callSystem?.ended(session, cause: cause)
        scheduleDismissal(session)
        scheduleRecentsRefresh()
    }

    func dismissCall(_ session: CallSession) {
        if activeCall === session { activeCall = nil }
    }

    private func scheduleDismissal(_ session: CallSession, after seconds: Double = 2.4) {
        Task {
            try? await Task.sleep(for: .seconds(seconds))
            if activeCall === session, !session.isLive { activeCall = nil }
        }
    }

    /// Ringback plays on the caller's device until the call is answered or goes to voicemail.
    func updateRingback() {
        guard let session = activeCall, session.role == .outgoing,
              session.phase == .calling || session.phase == .ringing, audioActive else {
            Tones.shared.stopRingback()
            return
        }
        Tones.shared.startRingback()
    }

    /// Ends every call and ring on this device without telling the server (sign-out, revoked session).
    func endEverythingLocally() async {
        for ring in rings.values { stopRing(ring, cause: .failed) }
        if let session = activeCall, session.isLive {
            session.phase = .ended
            callSystem?.ended(session, cause: .failed)
        }
        activeCall = nil
        Tones.shared.stopAll()
        await media.dropAllStandby()
        await media.disconnect()
    }

    // MARK: Recording notice

    /// This device has not agreed to the current recording notice yet.
    var needsRecordingNotice: Bool {
        #if DEBUG
        // A device driven by DevHooks has nobody to tap Agree.
        if DevHooks.autoAnswer || DevHooks.autoHandoff { return false }
        #if os(iOS)
        // Demo mode's screens are App Store screenshots of the app in use.
        if DemoServer.fixtures != nil { return false }
        #endif
        #endif
        return !RecordingNotice.isAccepted
    }

    /// Where the notice shows now, or nil while it waits: one about a live call shows on that
    /// call's screen, and waits while the call is minimized.
    var recordingNoticePlacement: RecordingNoticePlacement? {
        guard isSignedIn, let request = recordingNotice else { return nil }
        if request.action.isAnswered, let session = activeCall, session.isLive {
            return session.minimized ? nil : .callScreen
        }
        return .window
    }

    /// Right after sign-in, and on the first launch signed in after the notice changed: the notice
    /// once, before the home screen can be used, so that this device has normally agreed before a
    /// call can be answered from the system call screen.
    func offerRecordingNotice() {
        guard needsRecordingNotice, !RecordingNotice.wasOffered, recordingNotice == nil else { return }
        recordingNotice = RecordingNoticeRequest(action: .welcome)
        // The system prompts follow this notice, also when it comes back after a relaunch (the
        // flag set at sign-in lives only in memory).
        permissionsAfterNotice = true
    }

    /// Holds a call action until the person has agreed to the recording notice. Returns true when
    /// the action waits for the notice.
    func holdForRecordingNotice(_ action: RecordingNoticeRequest.Action) -> Bool {
        guard needsRecordingNotice else { return false }
        recordingNotice = RecordingNoticeRequest(action: action)
        callSystem?.showRecordingNotice(for: action.ring)
        return true
    }

    /// A call connects on this device before it agreed (answered from the system call screen, or
    /// agreed to an older notice): it joins with the microphone held (CallMedia starts and publishes
    /// none), so none of this person's audio reaches the room, the recording, the transcription or
    /// a representative, and the notice shows over it. The call shows muted meanwhile, as for a
    /// microphone without access, and an unmute snaps back (`microphoneUnavailable`). "Agree and
    /// continue" releases the microphone; "Not now" ends the call. Runs before the call joins and
    /// before the system call UI starts carrying it.
    func waitForRecordingNotice(_ session: CallSession) {
        guard needsRecordingNotice else { return }
        session.waitsForNotice = true
        // A mute that came with the call from another device is the person's own, and stays.
        if !session.muted {
            session.muted = true
            session.mutedForMicrophone = true
        }
        // The system call screen shows it muted too (CallKit; for a call it doesn't carry yet,
        // its start action does this).
        _ = callSystem?.requestMute(session, muted: true)
        showRecordingNoticeOverCall()
    }

    /// Unmute while the call waits for the recording notice: the notice comes forward instead.
    func askBeforeUnmuting(_ session: CallSession) {
        session.minimized = false
        showRecordingNoticeOverCall()
        callSystem?.showRecordingNotice(for: nil)
    }

    /// The notice over the live call that waits for it, in place of whatever call action was
    /// waiting for it, since this call now comes first.
    func showRecordingNoticeOverCall() {
        guard needsRecordingNotice, recordingNotice?.action.isAnswered != true else { return }
        recordingNotice = RecordingNoticeRequest(action: .answered)
    }

    /// "Agree and continue": remembers the agreement on this device and carries on with the call.
    func agreeToRecordingNotice() {
        guard let request = recordingNotice else { return }
        RecordingNotice.accept()
        // The call that waited with the microphone held goes on with it: closing the notice
        // publishes it (restoreCallMicrophone, after the system prompt if access is undecided),
        // and once it is published the app's mute is lifted (microphoneUnavailable).
        if let session = activeCall, session.waitsForNotice {
            session.waitsForNotice = false
            media.releaseMicrophone()
        }
        closeRecordingNotice()
        switch request.action {
        case .place(let ref, let video):
            placeCall(to: ref, video: video)
        case .answer(let ring):
            // Only while it still rings.
            if let ring = rings[ring.invitationID] { answer(ring, withoutVideo: ring.withoutVideo) }
        case .switchHere(let call):
            if let live = liveCalls[call.ringid], otherDevice(carrying: live) != nil { moveCallHere(live) }
        case .join(let call):
            if canJoin(liveCalls[call.ringid] ?? call) { joinCall(call) }
        case .welcome, .answered:
            break
        }
    }

    /// "Not now": drops the call action that waited, and over a call that waits with the
    /// microphone off, ends that call. The notice comes back before the next call, and the one
    /// after sign-in only after the next sign-in.
    func dismissRecordingNotice() {
        guard let request = recordingNotice else { return }
        RecordingNotice.markOffered()
        closeRecordingNotice()
        if request.action.isAnswered, let session = activeCall, session.isLive, session.waitsForNotice {
            hangUp()
        }
    }

    /// A notice waiting to answer a ring, or to join a call or move it here, goes away with that ring or call:
    /// the caller hung up, another device answered or declined, it stopped ringing, or the call
    /// ended or moved. Runs whenever the rings or calls change.
    func dropStaleRecordingNotice() {
        guard let action = recordingNotice?.action else { return }
        let gone = switch action {
        case .answer(let ring): rings[ring.invitationID] == nil
        case .switchHere(let call): liveCalls[call.ringid].flatMap { otherDevice(carrying: $0) } == nil
        case .join(let call): liveCalls[call.ringid].map { !canJoin($0) } ?? true
        case .welcome, .place, .answered: false
        }
        if gone { closeRecordingNotice() }
    }

    private func closeRecordingNotice() {
        let closed = recordingNotice?.action
        recordingNotice = nil
        // A notice about another call took the place of the one over this device's live call:
        // that call still has no agreement, so its notice comes back.
        if closed?.isAnswered == false, activeCall?.isLive == true { showRecordingNoticeOverCall() }
        guard permissionsAfterNotice else {
            Task {
                await restoreCallMicrophone()
                await restoreCallCamera()
            }
            return
        }
        permissionsAfterNotice = false
        Task { await requestPermissions() }
    }

    static func cause(for state: InvitationState) -> CallEndCause {
        switch state {
        case .accepted: .answeredElsewhere
        case .declined: .declinedElsewhere
        case .missed: .unanswered
        case .cancelled, .busy, .ringing, .unknown: .remoteEnded
        }
    }

    static func cause(for reason: RingingStoppedReason) -> CallEndCause {
        switch reason {
        case .acceptedElsewhere: .answeredElsewhere
        case .declined, .silenced: .declinedElsewhere
        case .missed: .unanswered
        case .cancelled, .unknown: .remoteEnded
        }
    }
}
