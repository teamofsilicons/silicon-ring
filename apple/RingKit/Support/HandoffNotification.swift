import UserNotifications

/// The notification that asks this device to take a call: the server's `call.handoff` push, and the
/// one the Mac posts itself while Ring runs but is not in front.
enum HandoffNotification {
    static let categoryID = "RING_HANDOFF"
    private static let takeAction = "TAKE"
    static let notNowAction = "NOT_NOW"

    static var category: UNNotificationCategory {
        UNNotificationCategory(
            identifier: categoryID,
            actions: [
                UNNotificationAction(identifier: takeAction, title: Labels.Handoff.take, options: [.foreground]),
                UNNotificationAction(identifier: notNowAction, title: Labels.Handoff.notNow, options: []),
            ],
            intentIdentifiers: [],
            options: [])
    }

    static func offer(in info: [AnyHashable: Any]) -> OfferedCall? {
        guard case .callHandoff(let ringid, _, let participants, _, let expiresAt) = PushPayload.parse(info) else { return nil }
        return OfferedCall(ringid: ringid, participants: participants, expiresAt: expiresAt)
    }

    /// Posts one from this device itself.
    static func post(_ offer: OfferedCall) {
        let content = UNMutableNotificationContent()
        content.title = offer.names.isEmpty ? "Continue your call here" : "Continue your call with \(offer.names.formatted(.list(type: .and)))"
        content.body = "Open Ring to take it here."
        content.categoryIdentifier = categoryID
        content.interruptionLevel = .timeSensitive
        content.sound = .default
        content.threadIdentifier = offer.ringid
        content.userInfo = [
            "type": "call.handoff", "ringid": offer.ringid, "expires_at": offer.expiresAt.formatted(.iso8601),
            "participants": offer.names.map { ["id": $0] },
        ]
        UNUserNotificationCenter.current().add(UNNotificationRequest(identifier: "handoff-\(offer.ringid)", content: content, trigger: nil))
    }

    /// Clears what still asks about a call whose offer is over.
    static func withdraw(_ ringid: String) {
        Task {
            let center = UNUserNotificationCenter.current()
            let gone = await center.deliveredNotifications().map(\.request)
                .filter { offer(in: $0.content.userInfo)?.ringid == ringid }
                .map(\.identifier)
            if !gone.isEmpty { center.removeDeliveredNotifications(withIdentifiers: gone) }
        }
    }

    /// Opening the notification takes the call, as its Take call button does.
    @MainActor
    static func answer(_ offer: OfferedCall, action: String) async {
        let model = AppModel.shared
        switch action {
        case notNowAction:
            model.offerEnded(ringid: offer.ringid)
            // Awaited: the app may be running only for this action.
            _ = try? await model.api.withdrawHandoff(offer.ringid)
        case UNNotificationDismissActionIdentifier:
            break
        default:
            model.takeOffer(offer)
        }
    }
}
