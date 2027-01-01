import Foundation

/// The notice that Ring records and transcribes calls, and which providers process it.
/// Each device asks once, right after sign-in and again before a call until it has agreed, and
/// remembers the answer.
enum RecordingNotice {
    /// Raise this when the notice's wording changes enough that people should agree again.
    static let version = 3
    private static let acceptedKey = "ring.recordingNotice.version"
    /// The version last put to the person signed in here and answered with "Not now".
    private static let offeredKey = "ring.recordingNotice.offered"

    static var isAccepted: Bool {
        UserDefaults.standard.integer(forKey: acceptedKey) >= version
    }

    static func accept() {
        UserDefaults.standard.set(version, forKey: acceptedKey)
    }

    /// Whether this sign-in has seen the current notice; the one after sign-in shows only until then.
    static var wasOffered: Bool {
        UserDefaults.standard.integer(forKey: offeredKey) >= version
    }

    static func markOffered() {
        UserDefaults.standard.set(version, forKey: offeredKey)
    }

    /// Signing out: the next sign-in shows the notice again, unless this device has agreed.
    static func resetOffer() {
        UserDefaults.standard.removeObject(forKey: offeredKey)
    }
}

/// The recording notice on screen, and the call action waiting for it.
struct RecordingNoticeRequest: Identifiable, Equatable, Sendable {
    enum Action: Equatable, Sendable {
        /// Right after sign-in, before any call: nothing waits.
        case welcome
        /// Calling this id.
        case place(String, video: Bool)
        /// Answering this ring in the app.
        case answer(IncomingRing)
        /// Moving this call here from another device.
        case switchHere(Call)
        /// Coming onto this call, which goes on without this account.
        case join(Call)
        /// A call this device already carries, connected before it agreed (answered from the system
        /// call screen, or with a newer notice). It goes on with this device's microphone off
        /// (`CallSession.waitsForNotice`), and the notice shows on its call screen above the
        /// controls: agreeing turns the microphone on, "Not now" ends the call.
        case answered

        var ring: IncomingRing? {
            if case .answer(let ring) = self { return ring }
            return nil
        }

        var isAnswered: Bool {
            if case .answered = self { return true }
            return false
        }
    }

    let id = UUID()
    var action: Action
}

/// Where the recording notice shows.
enum RecordingNoticePlacement: Equatable, Sendable {
    /// Over the whole window; nothing underneath responds until it is answered.
    case window
    /// On the screen of the live call it is about, over the people, leaving end
    /// and the audio route usable (mute stays on until the notice is answered).
    case callScreen
}
