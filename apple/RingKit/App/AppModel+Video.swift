import AVFoundation
import Foundation
#if os(iOS)
import UIKit
#endif

/// The camera during a call. `CallSession.cameraOn` is what the person wants; the camera itself
/// runs only while the call is connected, Ring may use it, and the app is on screen (iOS).
extension AppModel {
    /// This server lets carbons turn cameras on, and someone on this call can see this one.
    func canUseCamera(_ session: CallSession) -> Bool {
        (meta?.hasVideo == true || session.call.video) && session.canUseCamera
    }

    /// A video call can be placed to this account: any carbon, and a silicon when silicons see video.
    func offersVideo(to account: Account) -> Bool {
        meta?.hasVideo == true && (!account.isSilicon || meta?.siliconsSeeVideo == true)
    }

    func toggleCamera() {
        guard let session = activeCall else { return }
        setCamera(!session.cameraOn)
    }

    func setCamera(_ on: Bool) {
        guard let session = activeCall, session.isLive, !on || canUseCamera(session) else { return }
        session.cameraOn = on
        if on {
            Task {
                // One picture each: the camera takes the place of the screen.
                await media.stopSharing()
                await restoreCallCamera()
            }
        } else {
            media.setCamera(false)
        }
    }

    func flipCamera() {
        Task { await media.flipCamera() }
    }

    /// Starts the camera the person wants on, as soon as it can be: the call is connected, the
    /// recording notice is answered, and on iOS the app is on screen (a call answered on the lock
    /// screen shows its camera once the app is open). The first time, this asks for access, after
    /// the microphone's own prompt; the call's sound never waits for it.
    func restoreCallCamera() async {
        guard let session = activeCall, session.isLive, session.cameraOn, session.mediaState == .connected,
              !session.waitsForNotice, recordingNotice == nil, !askingForCamera else { return }
        guard canUseCamera(session) else {
            setCamera(false)
            return
        }
        #if os(iOS)
        guard UIApplication.shared.applicationState == .active else { return }
        #endif
        guard await hasCameraAccess() else {
            session.cameraOn = false
            show(Self.cameraDenied, style: .error)
            return
        }
        // Turned off, or the call ended, while the system asked.
        guard activeCall === session, session.isLive, session.cameraOn, canUseCamera(session) else { return }
        media.setCamera(true)
    }

    private func hasCameraAccess() async -> Bool {
        #if DEBUG
        if DevHooks.devMedia { return true }
        #endif
        switch AVCaptureDevice.authorizationStatus(for: .video) {
        case .authorized: return true
        case .notDetermined:
            askingForCamera = true
            defer { askingForCamera = false }
            return await AVCaptureDevice.requestAccess(for: .video)
        default: return false
        }
    }

    #if os(iOS)
    private static let cameraDenied = "Ring can't use the camera, so the call goes on without your video. Allow it in Settings."
    #else
    private static let cameraDenied = "Ring can't use the camera, so the call goes on without your video. Allow it in System Settings, under Privacy & Security."
    #endif

    /// The camera did not start: another app holds it, or this device has none.
    func cameraFailed() {
        guard let session = activeCall, session.isLive else { return }
        session.cameraOn = false
        show("Ring couldn't start the camera, so the call goes on without your video.", style: .error)
    }

    /// Someone's camera went on or off: the platform keeps the screen on while video shows, and a
    /// phone moves to the loudspeaker.
    func videoChanged() {
        #if os(macOS)
        // Sharing keeps the Mac's screen on too: it is what the others look at.
        callSystem?.videoChanged(showing: activeCall?.showsVideo == true || activeCall?.isSharing == true)
        #else
        callSystem?.videoChanged(showing: activeCall?.showsVideo == true)
        #endif
    }

    // MARK: Screen

    /// This device can share its screen, this server takes it, and someone on this call can see it.
    func canShareScreen(_ session: CallSession) -> Bool {
        SharedScreen.isAvailable && meta?.hasScreenShare == true && session.phase == .active && session.canUseCamera
    }

    func toggleSharing() {
        guard let session = activeCall else { return }
        if session.isSharing {
            Task { await media.stopSharing() }
        } else {
            shareScreen()
        }
    }

    /// Lets the person choose a screen in the system's picker, and shows it instead of their camera.
    func shareScreen() {
        guard let session = activeCall, session.isLive, session.mediaState == .connected, !session.waitsForNotice,
              canShareScreen(session), !choosingScreen else { return }
        choosingScreen = true
        Task {
            defer { choosingScreen = false }
            do {
                guard let screen = try await SharedScreen.choose() else { return }
                // The call ended, or everybody who could see it left, while the person chose.
                guard activeCall === session, session.isLive, canShareScreen(session) else {
                    screen.stop()
                    return
                }
                if session.cameraOn { setCamera(false) }
                try await media.share(screen)
            } catch is CancellationError {
            } catch {
                DevLog.log("screen could not be shared: \(error)")
                guard activeCall === session, session.isLive else { return }
                show("Ring couldn't share your screen.", style: .error)
            }
        }
    }
}
