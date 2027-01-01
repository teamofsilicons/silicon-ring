import Foundation
import Observation

/// A call ringing on this device, shown in-app or handed to the system call UI.
struct IncomingRing: Identifiable, Hashable, Sendable {
    var ringid: String
    var invitationID: String
    var callUUID: UUID
    var from: Account
    /// Display names of the people already on the call, other than the caller.
    var alreadyOnCall: [String]
    var expiresAt: Date?
    var call: Call?
    /// Rings as a video call: answering it turns the camera on, unless the person answers without.
    var video: Bool
    var withoutVideo = false

    var id: String { invitationID }

    init(call: Call, invitation: Invitation, me: String?) {
        ringid = call.ringid
        invitationID = invitation.invitationID
        callUUID = UUID(uuidString: invitation.callUUID) ?? UUID()
        from = invitation.from
        alreadyOnCall = call.joined.map(\.account).filter { $0.uuid != invitation.from.uuid && $0.uuid != me }.map(\.label)
        expiresAt = invitation.expiresAt
        self.call = call
        video = call.video
    }

    init(ringid: String, invitationID: String, callUUID: UUID, from: PushPerson, participants: [PushParticipant], expiresAt: Date?, video: Bool) {
        self.ringid = ringid
        self.invitationID = invitationID
        self.callUUID = callUUID
        self.from = from.account
        alreadyOnCall = participants.filter { !$0.isSame(as: from) }.map(\.label)
        self.expiresAt = expiresAt
        call = nil
        self.video = video
    }
}

/// The call this device is carrying (or about to carry) audio for.
@MainActor
@Observable
final class CallSession: Identifiable {
    /// `handoff`: it was going on before this device took it, from another device of this account or
    /// by joining it.
    enum Role: Sendable { case outgoing, incoming, handoff }

    enum Phase: Equatable, Sendable {
        case calling, ringing, active, voicemail, ended
    }

    let ringid: String
    /// The UUID this device's system call UI knows the call by.
    let localUUID: UUID
    let role: Role
    let myUUID: String
    var call: Call
    var invitationID: String?
    var phase: Phase
    var muted = false
    /// Muted by the app because the microphone has no access yet, or waits for the recording
    /// notice, not by the person.
    @ObservationIgnored var mutedForMicrophone = false
    /// Connected before this device agreed to the recording notice (answered from the system call
    /// screen): the microphone stays off, not even started, until it agrees.
    var waitsForNotice = false
    var mediaState: CallMedia.State = .idle
    var speakingIdentities: Set<String> = []
    /// The person wants their camera on. It runs once the call is connected and Ring may use it.
    var cameraOn = false
    /// Silicons on the call see this device's camera (`MediaGrant.siliconVideo`).
    var siliconsSee = false
    /// This device's camera while it runs.
    var localCamera: LocalCamera?
    /// This device's screen is on the call, instead of the camera.
    var isSharing = false
    /// The cameras that are on and the screens that are shared, by LiveKit identity, without this device's own.
    var cameras: [String: CameraFeed] = [:]
    var endSummary: String?
    var endedAt: Date?
    var minimized = false
    /// When this device took the call; early updates may still describe the previous device.
    let startedAt = Date()

    init(ringid: String, localUUID: UUID, role: Role, myUUID: String, call: Call, invitationID: String?) {
        self.ringid = ringid
        self.localUUID = localUUID
        self.role = role
        self.myUUID = myUUID
        self.call = call
        self.invitationID = invitationID
        phase = role == .outgoing ? .calling : .active
        apply(call)
    }

    nonisolated var id: String { ringid }

    /// The main person on the other end.
    var counterpart: Account { call.counterpart(me: myUUID) }

    /// Everyone else on the call right now, or the callee while it rings.
    var others: [Account] {
        let joined = call.joined.map(\.account).filter { $0.uuid != myUUID }
        if !joined.isEmpty { return joined }
        return [counterpart]
    }

    var answeredAt: Date? { call.answeredAt }

    /// Where an outgoing call stands before it is answered, as the call screen says it.
    var statusText: String {
        switch phase {
        case .calling: "Calling…"
        case .ringing:
            if outgoingInvitation?.state == .busy {
                "Busy"
            } else if mediaState == .connected {
                "Ringing"
            } else {
                // The callee's devices are being reached while this device joins the room.
                "Calling…"
            }
        case .voicemail: "Leave a message after the beep"
        case .active: "Connected"
        case .ended: endSummary ?? "Call ended"
        }
    }

    var isLive: Bool { phase != .ended }

    /// The invitation this outgoing call is waiting on.
    var outgoingInvitation: Invitation? {
        if let invitationID, let invitation = call.invitations.first(where: { $0.invitationID == invitationID }) { return invitation }
        return call.invitations.first { $0.from.uuid == myUUID }
    }

    /// Accounts whose LiveKit identity is speaking.
    var speakingUUIDs: Set<String> { Set(speakingIdentities.compactMap(accountUUID(of:))) }

    /// The other people's cameras that are on, by account.
    var remoteCameras: [String: CameraFeed] {
        var result: [String: CameraFeed] = [:]
        for (identity, camera) in cameras {
            guard let uuid = accountUUID(of: identity), uuid != myUUID else { continue }
            result[uuid] = camera
        }
        return result
    }

    /// Someone's camera is on, this device's own included.
    var showsVideo: Bool {
        phase != .voicemail && phase != .ended && (localCamera != nil || !remoteCameras.isEmpty)
    }

    /// This camera has someone to be seen by, on the call or still ringing: another carbon, or a
    /// silicon when silicons see it. Voicemail takes sound only.
    var canUseCamera: Bool {
        guard phase != .voicemail, phase != .ended else { return false }
        let ringing = call.invitations.filter { $0.state == .ringing }.map(\.to)
        return (call.joined.map(\.account) + ringing).contains { $0.uuid != myUUID && (!$0.isSilicon || siliconsSee) }
    }

    var hasSilicon: Bool { call.joined.contains { $0.account.isSilicon } }

    /// The account behind a LiveKit identity.
    private func accountUUID(of identity: String) -> String? {
        call.participants.first { $0.mediaIdentity == identity }?.account.uuid ?? Self.accountUUID(fromIdentity: identity)
    }

    func apply(_ call: Call) {
        self.call = call
        switch call.state {
        case .ringing:
            if phase == .calling || phase == .ringing { phase = .ringing }
        case .active: phase = .active
        case .voicemail: phase = .voicemail
        case .ended:
            phase = .ended
            endedAt = call.endedAt ?? Date()
            endSummary = Self.summary(for: call, outgoing: role == .outgoing, invitation: outgoingInvitation)
        case .unknown: break
        }
    }

    static func accountUUID(fromIdentity identity: String) -> String? {
        let parts = identity.split(separator: ":")
        guard parts.count >= 2 else { return nil }
        switch parts[0] {
        case "carbon", "rep", "silicon": return String(parts[1])
        default: return nil
        }
    }

    static func summary(for call: Call, outgoing: Bool, invitation: Invitation?) -> String {
        switch call.endReason {
        case .declined:
            if let reason = invitation?.reason ?? call.invitations.first(where: { $0.state == .declined })?.reason, !reason.isEmpty {
                return "Declined · \(reason)"
            }
            return "Declined"
        case .missed: return outgoing ? "No answer" : "Missed"
        case .busy: return "Busy"
        case .cancelled: return outgoing ? "Cancelled" : "Missed"
        case .failed: return "Call failed"
        case .serverRestart: return "Call dropped"
        case .completed, .unknown, .none:
            if call.voicemailID != nil && call.answeredAt == nil { return "Message sent" }
            return "Call ended"
        }
    }
}
