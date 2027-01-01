import AVFoundation
import Foundation
import LiveKit

/// A camera that is on, or a screen that somebody shares. Its track follows once this device has
/// subscribed to it.
struct CameraFeed {
    var track: VideoTrack?
    /// Somebody's screen, which shows whole.
    var isScreen = false
}

/// This device's own camera while it runs.
struct LocalCamera {
    var track: LocalVideoTrack
    /// Shown as in a mirror to the person themselves: every camera but the one on the back.
    var isMirrored: Bool
    /// There is a front and a back camera to switch between.
    var canFlip: Bool
}

/// One device's audio and video in a call's LiveKit room: publishes the microphone, and the camera
/// while the person wants it on, or the screen they share; subscribes to every remote track; reports
/// who is speaking and whose camera is on.
@MainActor
final class CallMedia: NSObject {
    enum State: Equatable {
        case idle, connecting, connected, reconnecting, disconnected
    }

    var onState: ((State) -> Void)?
    /// LiveKit identities currently speaking, including this device's own.
    var onSpeakers: ((Set<String>) -> Void)?
    /// The room dropped and LiveKit gave up reconnecting.
    var onLost: (() -> Void)?
    /// The microphone could not start for lack of access (true), or has started since (false).
    var onMicrophoneUnavailable: ((Bool) -> Void)?
    /// The cameras that are on and the screens that are shared, one picture for each LiveKit identity,
    /// without this device's own.
    var onCameras: (([String: CameraFeed]) -> Void)?
    /// This device's camera started, or was flipped; nil once it is off.
    var onLocalCamera: ((LocalCamera?) -> Void)?
    /// The camera could not start, and is off again.
    var onCameraFailed: (() -> Void)?
    /// This device's screen went on the call (true), or is off it again, whoever ended that.
    var onSharing: ((Bool) -> Void)?

    private(set) var state: State = .idle {
        didSet { if state != oldValue { onState?(state) } }
    }

    private final class StandbyEntry {
        let room: Room
        let identity: String
        var connectTask: Task<Bool, Never>?
        var unlocked = false
        var waiters: [CheckedContinuation<Bool, Never>] = []

        init(room: Room, identity: String) {
            self.room = room
            self.identity = identity
        }

        func resolve(_ ok: Bool) {
            if ok { unlocked = true }
            let pending = waiters
            waiters = []
            for continuation in pending {
                continuation.resume(returning: ok)
            }
        }
    }

    private var room: Room?
    private var standby: [String: StandbyEntry] = [:]
    private var generation = 0
    /// iOS: the microphone is published only once CallKit has activated the audio session;
    /// enabling it earlier makes LiveKit's engine fail (-3010) and the call drops.
    private var micPending: Bool?
    /// The microphone could not be published (no access yet, or denied): the call goes on without
    /// it, and `retryMicrophone` publishes it once access is granted.
    private var micFailed = false
    /// No microphone until this device agrees to the recording notice (a call answered on the
    /// system call screen before it did): like undecided access, nothing is started or published,
    /// pre-roll included, so nothing this person says reaches the room. `releaseMicrophone` lifts it.
    private var micHeld = false
    private var muted = false
    /// What the microphone hears before its track is published (see `Preroll`), and where that
    /// goes, until the microphone is published.
    private var preroll: Preroll?
    private var prerollTo: String?
    /// The person wants the camera on.
    private var cameraWanted = false
    /// iOS: the app is in the background, where it gets no camera.
    private var cameraPaused = false
    /// The camera runs and is published, unmuted.
    private var cameraRuns = false
    /// Published when the camera first starts; off mutes it, which also stops the camera itself.
    private var cameraTrack: LocalVideoTrack?
    private var cameraWork: Task<Void, Never>?
    /// The screen this device shares, from when it is being published on.
    private var screen: SharedScreen?

    /// The instance carrying the current call, told when the audio session becomes active.
    private static weak var current: CallMedia?
    #if os(iOS)
    private static var audioReady = false
    /// Told after the microphone starts or changes: LiveKit's voice processing reconfigures the
    /// audio session then, which drops a speaker override.
    static var microphoneChanged: (@MainActor () -> Void)?
    /// No microphone until access is decided: LiveKit would ask for it itself while the app is on
    /// screen, over the recording notice. AppModel.restoreCallMicrophone asks after the notice
    /// (join asks before connecting when no notice is up), then retries.
    private static var micUndecided: Bool { AVAudioApplication.shared.recordPermission == .undetermined }
    #else
    #if DEBUG
    /// LiveKit asks for the microphone itself on the Mac; a `-RingDevMedia` call never uses it, so
    /// it does not ask.
    private static var micUndecided: Bool {
        DevHooks.devMedia && AVAudioApplication.shared.recordPermission == .undetermined
    }
    #else
    private static let micUndecided = false
    #endif
    private static let audioReady = true
    #endif

    override init() {
        super.init()
        CallMedia.current = self
    }

    #if DEBUG
    /// `-RingDevMedia YES` keeps the audio engine off, so a test call neither hears nor plays anything.
    private static var engineAvailability: AudioEngineAvailability { DevHooks.devMedia ? .none : .default }
    #else
    private static let engineAvailability = AudioEngineAvailability.default
    #endif

    /// iOS hands the audio session to CallKit: LiveKit must not configure it, and its engine
    /// stays off until CallKit activates the session.
    static func prepareAudio() {
        #if DEBUG && os(macOS)
        if DevHooks.devMedia { try? AudioManager.shared.setEngineAvailability(.none) }
        #endif
        #if os(iOS)
        AudioManager.shared.audioSession.isAutomaticConfigurationEnabled = false
        try? AudioManager.shared.setEngineAvailability(.none)
        #endif
    }

    #if os(iOS)
    static func audioSessionActivated() {
        do {
            try AudioManager.shared.setEngineAvailability(engineAvailability)
        } catch {
            // Without microphone access LiveKit refuses to enable input; still play the call.
            try? AudioManager.shared.setEngineAvailability(AudioEngineAvailability(isInputAvailable: false, isOutputAvailable: true))
        }
        audioReady = true
        if let current {
            Task {
                await current.publishPendingMicrophone()
                current.retryMicrophoneIfAllowed()
            }
        }
    }

    static func audioSessionDeactivated() {
        audioReady = false
        try? AudioManager.shared.setEngineAvailability(.none)
    }
    #endif

    var localIdentity: String? { room?.localParticipant.identity?.stringValue }

    /// This device's voice feeds the live transcript, the representative and the recording, so it is
    /// published for speech quality: the platform's echo cancellation, noise suppression and gain
    /// control (Apple's voice processing), Opus at 32 kbps rather than LiveKit's 24 kbps speech preset,
    /// redundant audio (RED) against packet loss, and no DTX, which clips the start of words.
    ///
    /// The camera goes out as VP8, which every client decodes, in simulcast layers of up to
    /// 1280x720 at 30 fps. Adaptive stream asks others for the size shown (nothing while their
    /// video is off screen), and dynacast stops the layers nobody watches. The camera pauses in the
    /// background through `pauseCamera`: LiveKit's own way would turn it back on in the foreground
    /// even if the person, or voicemail, had turned it off meanwhile.
    private static var roomOptions: RoomOptions {
        RoomOptions(
            defaultCameraCaptureOptions: cameraOptions,
            defaultAudioCaptureOptions: AudioCaptureOptions(echoCancellation: true, autoGainControl: true, noiseSuppression: true),
            defaultVideoPublishOptions: VideoPublishOptions(
                encoding: VideoEncoding(maxBitrate: 1_700_000, maxFps: 30), simulcast: true, preferredCodec: .vp8),
            defaultAudioPublishOptions: AudioPublishOptions(encoding: AudioEncoding(maxBitrate: 32_000), dtx: false, red: true),
            adaptiveStream: true,
            dynacast: true,
            suspendLocalVideoTracksInBackground: false)
    }

    /// The front camera; on the Mac, the one the person chose in the system's video menu.
    private static var cameraOptions: CameraCaptureOptions {
        #if os(macOS)
        CameraCaptureOptions(device: AVCaptureDevice.systemPreferredCamera, position: .front, dimensions: .h720_169, fps: 30)
        #else
        CameraCaptureOptions(position: .front, dimensions: .h720_169, fps: 30)
        #endif
    }

    /// Pre-connects to LiveKit while a call rings, hidden and unable to hear or speak until
    /// `accept` unlocks permissions. Audio session and microphone stay untouched while ringing.
    func prepareStandby(ringid: String, grant: MediaGrant) {
        if let existing = standby[ringid], existing.identity == grant.identity,
           existing.room.connectionState != .disconnected {
            return
        }
        let previous = standby.removeValue(forKey: ringid)
        if let previous {
            previous.resolve(false)
            Task { await previous.room.disconnect() }
        }
        let room = Room(delegate: self, connectOptions: ConnectOptions(autoSubscribe: true), roomOptions: Self.roomOptions)
        let entry = StandbyEntry(room: room, identity: grant.identity)
        standby[ringid] = entry
        entry.connectTask = Task { [weak self, weak entry] in
            do {
                try await room.connect(url: grant.url, token: grant.token)
                guard let self, let entry, self.standby[ringid] === entry else {
                    await room.disconnect()
                    return false
                }
                if room.localParticipant.permissions.canPublish {
                    entry.resolve(true)
                }
                return room.connectionState == .connected
            } catch {
                if let self, let entry, self.standby[ringid] === entry {
                    self.standby.removeValue(forKey: ringid)
                    entry.resolve(false)
                }
                await room.disconnect()
                return false
            }
        }
    }

    func dropStandby(_ ringid: String) async {
        guard let entry = standby.removeValue(forKey: ringid) else { return }
        entry.connectTask?.cancel()
        entry.resolve(false)
        await entry.room.disconnect()
    }

    func dropAllStandby() async {
        let entries = Array(standby.values)
        standby.removeAll()
        for entry in entries {
            entry.connectTask?.cancel()
            entry.resolve(false)
            await entry.room.disconnect()
        }
    }

    private func waitStandbyUnlock(_ entry: StandbyEntry, timeout: Duration) async -> Bool {
        if entry.unlocked || entry.room.localParticipant.permissions.canPublish { return true }
        guard entry.room.connectionState == .connected else { return false }
        return await withCheckedContinuation { continuation in
            entry.waiters.append(continuation)
            Task { @MainActor [weak entry] in
                try? await Task.sleep(for: timeout)
                entry?.resolve(false)
            }
        }
    }

    func connect(_ grant: MediaGrant, muted: Bool, held: Bool = false, ringid: String? = nil) async throws {
        let entry = ringid.flatMap { standby.removeValue(forKey: $0) }
        await disconnect()
        generation += 1
        let turn = generation
        // Set before waiting: a mute meanwhile counts.
        self.muted = muted
        micHeld = held
        if let entry {
            // A room that is still being joined missed the unlocking, and is never let in with its token.
            if entry.identity == grant.identity, await waitStandbyUnlock(entry, timeout: .milliseconds(700)),
               generation == turn, entry.room.connectionState == .connected {
                let room = entry.room
                self.room = room
                state = .connected
                prerollTo = self.muted || micHeld ? nil : grant.prerollTo
                refreshCameras()
                if Self.audioReady {
                    try await publishMicrophoneOrRemember(room, muted: self.muted)
                    guard self.room === room else { throw CancellationError() }
                } else {
                    micPending = self.muted
                    DevLog.log("microphone waits for the audio session")
                }
                return
            }
            entry.connectTask?.cancel()
            entry.resolve(false)
            await entry.room.disconnect()
            // Hung up meanwhile.
            guard generation == turn else { throw CancellationError() }
        }
        let muted = self.muted
        let held = micHeld
        let room = Room(delegate: self, connectOptions: ConnectOptions(autoSubscribe: true), roomOptions: Self.roomOptions)
        self.room = room
        state = .connecting
        prerollTo = muted || held ? nil : grant.prerollTo
        // The microphone starts while the room is joined rather than after: what it hears meanwhile
        // (often the first words after answering) is the pre-roll, which ring-media puts in front
        // of the published track. Joining does not wait for it. On iOS it starts once CallKit has
        // activated the audio session.
        let starting = Self.audioReady && !Self.micUndecided && !held ? Task { await self.startPreroll() } : nil
        do {
            try await room.connect(url: grant.url, token: grant.token)
            await starting?.value
            // The call ended, or another began, while the room joined: say so, so the caller leaves
            // alone the room this instance carries now.
            guard self.room === room else { throw CancellationError() }
            state = .connected
            refreshCameras()
            if Self.audioReady {
                try await publishMicrophoneOrRemember(room, muted: muted)
                guard self.room === room else { throw CancellationError() }
            } else {
                // Remote audio plays as soon as the session is active; the microphone follows.
                micPending = muted
                DevLog.log("microphone waits for the audio session")
            }
        } catch {
            await starting?.value
            if self.room === room {
                self.room = nil
                state = .disconnected
                preroll?.discard()
                preroll = nil
            }
            await room.disconnect()
            throw error
        }
    }

    private func startPreroll() async {
        guard prerollTo != nil, preroll == nil else { return }
        let generation = generation
        let started = await Preroll.start(options: Self.roomOptions.defaultAudioCaptureOptions)
        // The call may have ended, or another begun, while the microphone started.
        guard generation == self.generation, prerollTo != nil else {
            started?.discard()
            return
        }
        preroll = started
        #if os(iOS)
        if started != nil { Self.microphoneChanged?() }
        #endif
    }

    /// Publishes exactly one microphone track; a muted participant keeps it published but muted.
    private func publishMicrophone(_ room: Room, muted: Bool) async throws {
        let muted = muted || self.muted
        if let preroll, let prerollTo, !muted {
            // The track the pre-roll was heard on, so ring-media can line the two up.
            self.prerollTo = nil
            await preroll.open(room, to: prerollTo)
            try await room.localParticipant.publish(audioTrack: preroll.track)
            preroll.published()
            // A mute tapped while the pre-roll stream opened or its track published must win.
            if self.muted { try await room.localParticipant.setMicrophone(enabled: false) }
        } else {
            preroll?.discard()
            preroll = nil
            try await room.localParticipant.setMicrophone(enabled: true)
            // Muting or unmuting while the track started decides, not the state on entry.
            if self.muted { try await room.localParticipant.setMicrophone(enabled: false) }
        }
        #if os(iOS)
        Self.microphoneChanged?()
        #endif
    }

    private func publishPendingMicrophone() async {
        guard let room, let muted = micPending else { return }
        micPending = nil
        if !muted, !Self.micUndecided, !micHeld { await startPreroll() }
        try? await publishMicrophoneOrRemember(room, muted: muted)
    }

    /// Publishes the microphone. Without microphone access (not asked yet, as on the lock screen, or
    /// denied) the call goes on without it, and `retryMicrophone` publishes it once access is
    /// granted; any other failure is thrown.
    private func publishMicrophoneOrRemember(_ room: Room, muted: Bool) async throws {
        if Self.micUndecided || micHeld {
            DevLog.log(micHeld ? "microphone waits for the recording notice" : "microphone waits for access")
            guard room === self.room else { return }
            preroll?.discard()
            preroll = nil
            markMicrophone(unavailable: true)
            return
        }
        do {
            try await publishMicrophone(room, muted: muted)
            if room === self.room {
                // Said every time, not only on a change: a rejoin starts from a fresh state but may
                // still carry the mute the app set while the microphone had no access.
                micFailed = false
                onMicrophoneUnavailable?(false)
            }
            DevLog.log("microphone published")
        } catch {
            DevLog.log("microphone publish failed: \(error)")
            // A room the call has left says nothing about this call's microphone.
            guard room === self.room else { return }
            preroll?.discard()
            preroll = nil
            let noAccess = (error as? LiveKitError)?.type == .deviceAccessDenied
                || AVAudioApplication.shared.recordPermission != .granted
            guard noAccess else { throw error }
            markMicrophone(unavailable: true)
        }
    }

    private func markMicrophone(unavailable: Bool) {
        guard micFailed != unavailable else { return }
        micFailed = unavailable
        onMicrophoneUnavailable?(unavailable)
    }

    /// The person agreed to the recording notice: the microphone may start (`retryMicrophone`, or
    /// the join still under way).
    func releaseMicrophone() {
        micHeld = false
    }

    /// Publishes the microphone that failed to start, once the app has microphone access.
    func retryMicrophone() async {
        guard micFailed, !micHeld, let room, state == .connected else { return }
        #if os(iOS)
        guard Self.audioReady else { return }
        // Starting the microphone reconfigures the session, which drops a speaker override; keep it.
        Self.microphoneChanged?()
        // The engine was left output-only when input was refused; turn input back on.
        try? AudioManager.shared.setEngineAvailability(Self.engineAvailability)
        #endif
        try? await publishMicrophoneOrRemember(room, muted: muted)
    }

    /// A retry that a reconnect or an inactive audio session held back.
    private func retryMicrophoneIfAllowed() {
        guard micFailed, !micHeld, AVAudioApplication.shared.recordPermission == .granted else { return }
        Task { await retryMicrophone() }
    }

    func setMuted(_ muted: Bool) async {
        self.muted = muted
        // Nothing more is heard once muted, pre-roll included.
        if muted { preroll?.stop() }
        // Held for the recording notice, also while the room joins: nothing starts, and the call
        // shows muted again.
        if !muted, micHeld {
            onMicrophoneUnavailable?(true)
            return
        }
        if micPending != nil {
            micPending = muted
            return
        }
        guard let room else { return }
        // Unmuting a microphone that has no access yet can't be heard (and would make LiveKit ask
        // for access itself): the call shows muted again.
        if !muted, micFailed, Self.micUndecided {
            onMicrophoneUnavailable?(true)
            return
        }
        if (try? await room.localParticipant.setMicrophone(enabled: !muted)) != nil {
            if !muted { markMicrophone(unavailable: false) }
        } else if !muted, micFailed {
            onMicrophoneUnavailable?(true)
        }
        #if os(iOS)
        Self.microphoneChanged?()
        #endif
    }

    func disconnect() async {
        micPending = nil
        micFailed = false
        micHeld = false
        prerollTo = nil
        preroll?.discard()
        preroll = nil
        cameraWanted = false
        generation += 1
        guard let room else { return }
        self.room = nil
        state = .idle
        forgetCameras()
        await room.disconnect()
    }

    // MARK: Camera

    /// Turns this device's camera on or off, once the call is connected. The caller has access to
    /// the camera already.
    func setCamera(_ on: Bool) {
        cameraWanted = on
        updateCamera()
    }

    /// iOS gives no camera in the background: it pauses there and comes back in the foreground.
    func pauseCamera(_ paused: Bool) {
        cameraPaused = paused
        updateCamera()
    }

    /// Switches between the front and the back camera.
    func flipCamera() async {
        guard cameraRuns, let track = cameraTrack else { return }
        #if DEBUG
        if let camera = track.capturer as? BufferCapturer { DevCamera.flip(camera) }
        #endif
        do {
            try await (track.capturer as? CameraCapturer)?.switchCameraPosition()
        } catch {
            DevLog.log("camera flip failed: \(error)")
        }
        guard cameraRuns, cameraTrack === track else { return }
        await reportLocalCamera(track)
    }

    /// Brings the camera in line with what is wanted, one step at a time: a change made while it
    /// starts or stops is picked up when that is done.
    private func updateCamera() {
        guard cameraWork == nil else { return }
        cameraWork = Task {
            while let room, cameraRuns != (cameraWanted && !cameraPaused) {
                if cameraRuns {
                    cameraRuns = false
                    onLocalCamera?(nil)
                    do {
                        try await cameraTrack?.mute()
                    } catch {
                        DevLog.log("camera could not stop: \(error)")
                    }
                } else {
                    // While reconnecting nothing can be published; `handleConnection` tries again.
                    guard state == .connected else { break }
                    do {
                        try await startCamera(in: room)
                        DevLog.log("camera on")
                    } catch {
                        DevLog.log("camera could not start: \(error)")
                        guard room === self.room else { continue }
                        cameraRuns = false
                        onLocalCamera?(nil)
                        // Off, or in the background, meanwhile: not a failure.
                        guard cameraWanted, !cameraPaused, state == .connected else { continue }
                        cameraWanted = false
                        onCameraFailed?()
                    }
                }
            }
            cameraWork = nil
        }
    }

    /// The camera starts, and its first picture arrives, before the track is published: LiveKit
    /// publishes one track at a time, and a mute tapped meanwhile must not wait for a camera.
    private func startCamera(in room: Room) async throws {
        if let track = cameraTrack {
            try await track.unmute()
            guard room === self.room else {
                try? await track.stop()
                return
            }
            cameraRuns = true
            await reportLocalCamera(track)
            return
        }
        let track = await Self.makeCameraTrack()
        do {
            try await track.start()
            for _ in 0..<100 where track.capturer.dimensions == nil {
                try await Task.sleep(for: .milliseconds(50))
            }
            guard room === self.room, cameraWanted, !cameraPaused else { throw CancellationError() }
            await reportLocalCamera(track)
            try await room.localParticipant.publish(videoTrack: track)
        } catch {
            try? await track.stop()
            throw error
        }
        guard room === self.room else {
            // The room stops what it published when it disconnects; this one had already gone.
            try? await track.stop()
            return
        }
        cameraTrack = track
        cameraRuns = true
    }

    // MARK: Screen

    /// Shows a screen to the call. The caller has turned the camera off: everybody has one picture.
    /// Throws `CancellationError` when sharing stopped, or the call ended, meanwhile.
    func share(_ screen: SharedScreen) async throws {
        guard let room, state == .connected, self.screen == nil else {
            screen.stop()
            throw CancellationError()
        }
        self.screen = screen
        screen.onEnded = { [weak self] in
            Task { await self?.stopSharing() }
        }
        do {
            try await screen.track.start()
            // Its first picture, before publishing holds up a mute (`startCamera`).
            for _ in 0..<100 where screen.track.capturer.dimensions == nil {
                try await Task.sleep(for: .milliseconds(50))
            }
            guard self.screen === screen else { throw CancellationError() }
            try await room.localParticipant.publish(videoTrack: screen.track, options: SharedScreen.publishOptions)
        } catch {
            if self.screen === screen { self.screen = nil }
            screen.stop()
            try? await screen.track.stop()
            throw error
        }
        guard self.screen === screen else {
            await Self.withdraw(screen, from: room)
            throw CancellationError()
        }
        DevLog.log("screen shared")
        onSharing?(true)
    }

    func stopSharing() async {
        guard let screen else { return }
        self.screen = nil
        screen.stop()
        onSharing?(false)
        if let room { await Self.withdraw(screen, from: room) }
    }

    /// Takes the track out of the room, which also stops it. Nothing to do while it is still being
    /// published: `share` sees to that.
    private static func withdraw(_ screen: SharedScreen, from room: Room) async {
        guard let publication = room.localParticipant.localVideoTracks.first(where: { $0.track === screen.track }) else { return }
        do {
            try await room.localParticipant.unpublish(publication: publication)
        } catch {
            DevLog.log("screen could not be withdrawn: \(error)")
        }
    }

    private static func makeCameraTrack() async -> LocalVideoTrack {
        #if DEBUG
        if DevCamera.isUsed { return await DevCamera.makeTrack() }
        #endif
        let track = await LocalVideoTrack.createCameraTrack(options: cameraOptions)
        // iPad: the camera goes on in Split View and Slide Over, where the system allows it.
        if let camera = track.capturer as? CameraCapturer, camera.isMultitaskingAccessSupported {
            camera.isMultitaskingAccessEnabled = true
        }
        return track
    }

    private func reportLocalCamera(_ track: LocalVideoTrack) async {
        #if DEBUG
        if let camera = track.capturer as? BufferCapturer {
            onLocalCamera?(LocalCamera(track: track, isMirrored: DevCamera.isFront(camera), canFlip: Metrics.isTouch))
            return
        }
        #endif
        let position = (track.capturer as? CameraCapturer)?.position
        #if os(iOS)
        let canFlip = (try? await CameraCapturer.canSwitchPosition()) ?? false
        // Turned off, or in the background, meanwhile.
        guard cameraWanted, !cameraPaused else { return }
        #else
        let canFlip = false
        #endif
        onLocalCamera?(LocalCamera(track: track, isMirrored: position != .back, canFlip: canFlip))
    }

    /// Whose camera is on right now, from the room itself, so the order events arrive in never matters.
    /// Somebody who shares their screen is seen by that.
    private func refreshCameras() {
        guard let room else { return }
        var cameras: [String: CameraFeed] = [:]
        for participant in room.remoteParticipants.values {
            let on = participant.videoTracks.filter { !$0.isMuted }
            guard let identity = participant.identity?.stringValue,
                  let shown = on.first(where: { $0.source == .screenShareVideo }) ?? on.first(where: { $0.source == .camera }) else { continue }
            cameras[identity] = CameraFeed(track: shown.track as? VideoTrack, isScreen: shown.source == .screenShareVideo)
        }
        onCameras?(cameras)
    }

    /// The room is gone, and every camera and shared screen with it.
    private func forgetCameras() {
        cameraTrack = nil
        cameraRuns = false
        if let screen {
            self.screen = nil
            screen.stop()
            onSharing?(false)
        }
        onLocalCamera?(nil)
        onCameras?([:])
    }

    #if os(macOS)
    var outputDevices: [AudioDevice] { AudioManager.shared.outputDevices }

    var outputDeviceID: String { AudioManager.shared.outputDevice.deviceId }

    func selectOutput(_ device: AudioDevice) {
        AudioManager.shared.outputDevice = device
    }
    #endif

    private func handleConnection(_ connectionState: ConnectionState, room: Room) {
        if let (ringid, entry) = standby.first(where: { $0.value.room === room }) {
            if connectionState == .disconnected {
                standby.removeValue(forKey: ringid)
                entry.resolve(false)
            }
            return
        }
        guard room === self.room else { return }
        switch connectionState {
        case .connected:
            state = .connected
            retryMicrophoneIfAllowed()
            refreshCameras()
            updateCamera()
        case .reconnecting: state = .reconnecting
        case .connecting: state = .connecting
        case .disconnected, .disconnecting:
            if state == .connected || state == .reconnecting {
                self.room = nil
                state = .disconnected
                forgetCameras()
                onLost?()
            }
        }
    }
}

extension CallMedia: RoomDelegate {
    nonisolated func room(_ room: Room, didUpdateSpeakingParticipants participants: [LiveKit.Participant]) {
        let identities = Set(participants.compactMap { $0.identity?.stringValue })
        Task { @MainActor [weak self] in
            guard let self, room === self.room else { return }
            self.onSpeakers?(identities)
        }
    }

    nonisolated func room(_ room: Room, didUpdateConnectionState connectionState: ConnectionState, from oldConnectionState: ConnectionState) {
        Task { @MainActor [weak self] in
            self?.handleConnection(connectionState, room: room)
        }
    }

    nonisolated func room(_ room: Room, participant: LiveKit.Participant, didUpdatePermissions permissions: ParticipantPermissions) {
        guard participant === room.localParticipant, permissions.canPublish else { return }
        Task { @MainActor [weak self] in
            guard let self else { return }
            if let entry = self.standby.values.first(where: { $0.room === room }) {
                entry.resolve(true)
            }
        }
    }

    nonisolated func room(_ room: Room, participant: LocalParticipant, remoteDidSubscribeTrack publication: LocalTrackPublication) {
        Task { @MainActor [weak self] in
            guard let self, room === self.room else { return }
            self.preroll?.subscribed()
        }
    }

    // Any of these can turn someone's camera on or off.

    nonisolated func room(_ room: Room, participant: RemoteParticipant, didPublishTrack publication: RemoteTrackPublication) {
        camerasChanged(in: room)
    }

    nonisolated func room(_ room: Room, participant: RemoteParticipant, didUnpublishTrack publication: RemoteTrackPublication) {
        camerasChanged(in: room)
    }

    nonisolated func room(_ room: Room, participant: RemoteParticipant, didSubscribeTrack publication: RemoteTrackPublication) {
        camerasChanged(in: room)
    }

    nonisolated func room(_ room: Room, participant: RemoteParticipant, didUnsubscribeTrack publication: RemoteTrackPublication) {
        camerasChanged(in: room)
    }

    nonisolated func room(_ room: Room, participant: LiveKit.Participant, trackPublication: TrackPublication, didUpdateIsMuted isMuted: Bool) {
        camerasChanged(in: room)
    }

    nonisolated func room(_ room: Room, participantDidDisconnect participant: RemoteParticipant) {
        camerasChanged(in: room)
    }

    private nonisolated func camerasChanged(in room: Room) {
        Task { @MainActor [weak self] in
            guard let self, room === self.room else { return }
            self.refreshCameras()
        }
    }
}

/// The microphone's pre-roll: what it hears from the moment the call is answered, while the call's
/// audio connects and before the published track reaches anyone. It streams to ring-media
/// (`MediaGrant.prerollTo`) as LiveKit pre-connect audio (16-bit little-endian PCM), and ring-media
/// puts it in front of the live track, so the first words reach the recording, the transcript and
/// a silicon's representative.
@MainActor
private final class Preroll {
    /// LiveKit's topic for pre-connect audio, which ring-media reads.
    static let topic = "lk.agent.pre-connect-audio-buffer"
    /// Full speech bandwidth at half the bytes of 48 kHz, which matters on a mobile uplink.
    static let sampleRate = 24000
    /// After the track is first subscribed the pre-roll runs on this long, so it overlaps the live
    /// audio ring-media lines it up with.
    static let tail: Duration = .milliseconds(600)
    /// It ends this long after publishing in any case: LiveKit does not tell a publisher that the
    /// (hidden) recorder subscribed.
    static let limit: Duration = .seconds(4)
    /// The most kept while connecting (15 s), and roughly how much goes out at a time (0.1 s).
    static let maxBytes = sampleRate * 2 * 15
    static let sendBytes = sampleRate * 2 / 10

    let track: LocalAudioTrack
    private let recorder: LocalAudioTrackRecorder
    private var pending = Data()
    private var writer: ByteStreamWriter?
    private var sending: Task<Void, Never>?
    private var isPublished = false
    private var stopped = false

    private init(track: LocalAudioTrack, recorder: LocalAudioTrackRecorder) {
        self.track = track
        self.recorder = recorder
    }

    /// Starts a microphone track and listens to it; nil when the microphone cannot start.
    static func start(options: AudioCaptureOptions) async -> Preroll? {
        let track = await LocalAudioTrack.createTrack(options: options)
        let recorder = LocalAudioTrackRecorder(track: track, format: .pcmFormatInt16, sampleRate: sampleRate)
        let stream: LocalAudioTrackRecorder.Stream
        do {
            stream = try await recorder.start()
        } catch {
            DevLog.log("pre-roll could not start: \(error)")
            try? await track.stop()
            return nil
        }
        let preroll = Preroll(track: track, recorder: recorder)
        Task { [weak preroll] in
            for await data in stream {
                preroll?.capture(data)
            }
        }
        return preroll
    }

    /// Opens the stream to `identity`. Done before the track is published, so ring-media expects the
    /// pre-roll by the time the track arrives.
    func open(_ room: Room, to identity: String) async {
        guard !stopped else { return }
        do {
            writer = try await room.localParticipant.streamBytes(options: StreamByteOptions(
                topic: Self.topic,
                attributes: ["sampleRate": "\(Self.sampleRate)", "channels": "1"],
                destinationIdentities: [LiveKit.Participant.Identity(from: identity)]))
        } catch {
            DevLog.log("pre-roll could not open: \(error)")
            stop()
            return
        }
        send(closing: stopped)
    }

    /// The track went out: the pre-roll ends once it has been heard.
    func published() {
        isPublished = true
        Task { [weak self] in
            try? await Task.sleep(for: Self.limit)
            self?.stop()
        }
    }

    func subscribed() {
        Task { [weak self] in
            try? await Task.sleep(for: Self.tail)
            self?.stop()
        }
    }

    /// Stops listening; whatever was heard is still sent, then the stream closes.
    func stop() {
        guard !stopped else { return }
        stopped = true
        recorder.stop()
        send(closing: true)
    }

    /// Stops, and releases the microphone if its track was never published.
    func discard() {
        stop()
        guard !isPublished else { return }
        let track = track
        Task { try? await track.stop() }
    }

    private func capture(_ data: Data) {
        guard !stopped else { return }
        pending.append(data)
        if writer == nil {
            if pending.count > Self.maxBytes { pending.removeFirst(pending.count - Self.maxBytes) }
        } else if pending.count >= Self.sendBytes {
            send(closing: false)
        }
    }

    private func send(closing: Bool) {
        guard let writer else { return }
        let bytes = pending
        pending = Data()
        let previous = sending
        sending = Task {
            await previous?.value
            if !bytes.isEmpty { try? await writer.write(bytes) }
            if closing { try? await writer.close() }
        }
    }
}
