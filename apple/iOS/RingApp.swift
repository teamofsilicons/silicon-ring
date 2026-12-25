import Intents
import SwiftUI
import UIKit
import UserNotifications

@main
struct RingApp: App {
    @UIApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @Environment(\.scenePhase) private var scenePhase

    init() {
        #if DEBUG
        DevHooks.applyLaunchArguments()
        #endif
    }

    var body: some Scene {
        WindowGroup {
            RootView()
                .environment(AppModel.shared)
                .onOpenURL { url in
                    // A link to a call. Sign-in callbacks go to ASWebAuthenticationSession instead.
                    AppModel.shared.open(url)
                }
                .onContinueUserActivity(NSStringFromClass(INStartCallIntent.self)) { activity in
                    // A Ring call tapped in the Phone app's Recents: its handle is the person's Ring id.
                    let intent = activity.interaction?.intent as? INStartCallIntent
                    let video = intent?.callCapability == .videoCall
                    let model = AppModel.shared
                    if video, let session = model.activeCall, session.isLive {
                        // The video button on the system call screen.
                        session.minimized = false
                        model.setCamera(true)
                        return
                    }
                    guard let id = intent?.contacts?.first?.personHandle?.value else { return }
                    model.placeCall(to: id, video: video)
                }
        }
        .onChange(of: scenePhase) { _, phase in
            let model = AppModel.shared
            switch phase {
            case .active:
                model.media.pauseCamera(false)
                model.resume()
                #if DEBUG
                if DevHooks.keepAwake { UIApplication.shared.isIdleTimerDisabled = true }
                #endif
            case .background:
                // A call ringing in-app keeps ringing through CallKit once the app leaves the screen.
                model.handOffInAppRingsToSystem()
                model.media.pauseCamera(true)
            default:
                break
            }
        }
    }
}

@MainActor
final class AppDelegate: NSObject, UIApplicationDelegate, UNUserNotificationCenterDelegate {
    func application(_ application: UIApplication, didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil) -> Bool {
        MainActor.assumeIsolated {
            let model = AppModel.shared
            CallMedia.prepareAudio()
            CallKitBridge.shared.install(model: model)
            UNUserNotificationCenter.current().delegate = self
            UNUserNotificationCenter.current().setNotificationCategories([HandoffNotification.category])
            model.start()
            application.registerForRemoteNotifications()
        }
        return true
    }

    func application(_ application: UIApplication, didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data) {
        let token = deviceToken.map { String(format: "%02x", $0) }.joined()
        MainActor.assumeIsolated { AppModel.shared.apnsToken = token }
    }

    func application(_ application: UIApplication, didFailToRegisterForRemoteNotificationsWithError error: Error) {}

    // Missed calls and voicemail arrive as ordinary alerts; show them even in the foreground. A call
    // offered to this device asks in the app itself while that is in front.
    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification) async -> UNNotificationPresentationOptions {
        let info = notification.request.content.userInfo
        if let offer = HandoffNotification.offer(in: info) {
            await MainActor.run { AppModel.shared.present(offer) }
            return []
        }
        return [.banner, .list, .sound]
    }

    /// UIKit takes a snapshot of the app in this completion handler and aborts off the main thread,
    /// which is where an `async` version of this method would call it.
    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        let info = response.notification.request.content.userInfo
        let offer = HandoffNotification.offer(in: info)
        let type = info["type"] as? String
        let ringid = info["ringid"] as? String
        let action = response.actionIdentifier
        nonisolated(unsafe) let completion = completionHandler
        Task { @MainActor in
            if let offer {
                await HandoffNotification.answer(offer, action: action)
            } else {
                AppModel.shared.openNotification(type: type, ringid: ringid)
            }
            completion()
        }
    }
}
