import Foundation

/// A call one of this account's other devices is on, and that this device was asked to take.
struct OfferedCall: Identifiable, Hashable, Sendable {
    var ringid: String
    /// The others on the call.
    var names: [String]
    var expiresAt: Date

    var id: String { ringid }

    init(call: Call, offer: HandoffOffer, me: String?) {
        ringid = offer.ringid
        let joined = call.joined.map(\.account).filter { $0.uuid != me }
        names = (joined.isEmpty ? call.others(me: me) : joined).map(\.label)
        expiresAt = offer.expiresAt
    }

    /// From a push, which may come without an end; an offer stands for a minute.
    init(ringid: String, participants: [PushParticipant], expiresAt: Date?) {
        self.ringid = ringid
        names = participants.map(\.label)
        self.expiresAt = expiresAt ?? Date().addingTimeInterval(60)
    }

    /// "Continue your call with Alice and Carol here?"
    var question: String {
        names.isEmpty ? "Continue your call here?" : "Continue your call with \(names.formatted(.list(type: .and))) here?"
    }
}
