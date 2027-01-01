#if DEBUG
import Foundation

/// Debug-only launch arguments for driving Ring on a device nobody is holding, for example from
/// `xcrun devicectl device process launch … -- -RingAutoAnswer YES`. Compiled out of Release.
///
/// - `-RingDevSession rst_… -RingDevAccountUUID … -RingDevAccountID c:… -RingDevDeviceID dev_…`
///   installs a session minted on a development server.
/// - `-RingAutoAnswer YES` answers incoming calls after two seconds.
/// - `-RingAutoHandoff YES` moves this account's call here when another device carries it, and takes
///   a call offered to this device.
/// - `-RingDevCall c:…` calls that person once Ring is signed in; with `-RingDevVideo YES` it is a
///   video call. `-RingDevVideo YES` also turns the camera on in a call answered or moved here.
/// - `-RingDevShare YES` shares a screen ten seconds into a call: with `-RingDevMedia YES`, and on the
///   simulator, a drawn one, or on the Mac Ring's own window; otherwise the system's picker opens.
/// - `-RingDevJoin YES` joins a call that goes on without this account.
/// - `-RingDevOffer <device name>` offers the call to that device of this account five seconds in.
/// - `-RingDevMedia YES` uses a drawn picture for the camera, leaves the audio engine off and rings
///   silently, so a test call touches neither the real camera nor the microphone (DevCamera.swift).
///   The simulator has no camera and always draws one.
/// - `-RingKeepAwake YES` keeps the screen on while Ring is in the foreground.
/// - `-RingDemo recents|call|incoming|voicemail|dialer` (iPhone and iPad) opens one screen filled
///   with made-up people and calls, for App Store screenshots. It needs no server (DemoMode.swift).
enum DevHooks {
    private static var defaults: UserDefaults { .standard }

    // Launch arguments only reach launches made with them, but a VoIP push wakes the app without
    // any, so each flag is remembered until a later launch passes it again.
    static var autoAnswer: Bool { flag("RingAutoAnswer") }
    static var autoHandoff: Bool { flag("RingAutoHandoff") }
    static var keepAwake: Bool { flag("RingKeepAwake") }
    /// `-RingForceCallKit YES`: ring through CallKit even in the foreground, so the system call
    /// flow (CXAnswer → fulfil → audio session → media) runs on a device nobody is holding.
    static var forceCallKit: Bool { flag("RingForceCallKit") }
    /// The simulator has no system call screen, and iOS ends any call CallKit carries without one,
    /// so there Ring carries calls the way it does when CallKit refuses them.
    static var withoutCallKit: Bool {
        #if targetEnvironment(simulator)
        !forceCallKit
        #else
        false
        #endif
    }
    static var devMedia: Bool { flag("RingDevMedia") }
    static var devVideo: Bool { launchValue("RingDevVideo")?.lowercased() == "yes" }

    private static func launchValue(_ name: String) -> String? {
        let args = ProcessInfo.processInfo.arguments
        guard let index = args.firstIndex(of: "-\(name)"), index + 1 < args.count else { return nil }
        return args[index + 1]
    }

    private static func flag(_ name: String) -> Bool {
        if let launched = launchValue(name) {
            let on = ["yes", "true", "1"].contains(launched.lowercased())
            defaults.set(on, forKey: "ring.dev.\(name)")
            return on
        }
        return defaults.bool(forKey: "ring.dev.\(name)")
    }

    /// Runs before `AppModel.shared` exists, so an installed session is picked up on load.
    @MainActor
    static func applyLaunchArguments() {
        #if os(iOS) && targetEnvironment(simulator)
        // Simulator only: demo mode replaces the signed-in session, which on a real device would
        // leave its server session and VoIP registration behind.
        if let scene = launchValue("RingDemo").flatMap(DemoScene.init(rawValue:)) {
            DemoMode.start(scene)
            return
        }
        #endif
        // `-RingDevServer https://…` persists like the developer setting, so push-woken launches
        // (which get no arguments) keep talking to the same server.
        if let server = launchValue("RingDevServer").flatMap(ServerConfig.normalize) {
            ServerConfig.saved = server == ServerConfig.defaultURL ? nil : server
        }
        if let token = defaults.string(forKey: "RingDevSession"),
           let uuid = defaults.string(forKey: "RingDevAccountUUID"),
           let id = defaults.string(forKey: "RingDevAccountID"),
           let deviceID = defaults.string(forKey: "RingDevDeviceID"),
           SessionStore.load()?.token != token {
            SessionStore.save(StoredSession(
                token: token, server: ServerConfig.current, accountUUID: uuid, accountID: id,
                deviceID: deviceID, expiresAt: Date().addingTimeInterval(30 * 86_400)))
        }
    }

    /// Runs once the app is signed in and connected.
    @MainActor
    static func ready(model: AppModel) {
        guard !called, let ref = launchValue("RingDevCall") else { return }
        called = true
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(2))
            model.placeCall(to: ref, video: devVideo)
        }
    }

    @MainActor private static var called = false

    /// Runs when this device has joined a call.
    @MainActor
    static func joined(_ session: CallSession, model: AppModel) {
        if devVideo, session.role != .outgoing { model.setCamera(true) }
        if launchValue("RingDevShare")?.lowercased() == "yes" {
            Task { @MainActor in
                try? await Task.sleep(for: .seconds(10))
                if model.activeCall === session { model.shareScreen() }
            }
        }
        guard let name = launchValue("RingDevOffer") else { return }
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(5))
            await model.refreshDevices()
            guard model.activeCall === session, let device = model.moveTargets.first(where: { $0.label == name }) else { return }
            model.offerCall(to: device)
        }
    }

    @MainActor
    static func offered(model: AppModel) {
        guard autoHandoff else { return }
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(3))
            if let offer = model.offeredCall { model.takeOffer(offer) }
        }
    }

    @MainActor
    static func ringPresented(_ ring: IncomingRing, model: AppModel) {
        guard autoAnswer else { return }
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(2))
            guard model.rings[ring.invitationID] != nil else { return }
            model.answer(ring)
        }
    }

    @MainActor
    static func callChanged(model: AppModel) {
        if launchValue("RingDevJoin")?.lowercased() == "yes", model.activeCall?.isLive != true,
           let call = model.liveCalls.values.first(where: { $0.state == .active && model.canJoin($0) }) {
            model.joinCall(call)
        }
        guard autoHandoff, let elsewhere = model.callOnOtherDevice else { return }
        let ringid = elsewhere.call.ringid
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(3))
            guard let current = model.callOnOtherDevice, current.call.ringid == ringid else { return }
            model.switchHere(current.call)
        }
    }
}
#endif
