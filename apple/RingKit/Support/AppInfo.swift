import AVFoundation
import Foundation
#if canImport(UIKit)
import UIKit
#endif

/// Facts about this build and device that the server needs.
enum AppInfo {
    static var version: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "1.0.0"
    }

    static var build: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "1"
    }

    /// This app tells people when silicons can see their video (the recording notice, and a line on
    /// the call), so they may: `MediaGrant.siliconVideo` says whether they do. Where the system plays
    /// recordings and voicemail as Ring stores them (Opus in MP4), it takes them that way; elsewhere
    /// Ring makes a WAV, some fifty times larger.
    static let supports = AVURLAsset.isPlayableExtendedMIMEType("audio/mp4; codecs=\"Opus\"")
        ? "silicon_video, opus_audio" : "silicon_video"

    static var userAgent: String {
        #if os(iOS)
        "Ring/\(version) (iOS)"
        #else
        "Ring/\(version) (macOS)"
        #endif
    }

    @MainActor
    static var platform: Platform {
        #if os(iOS)
        UIDevice.current.userInterfaceIdiom == .pad ? .ipados : .ios
        #else
        .macos
        #endif
    }

    /// The default name for this device; the user can rename it in Settings.
    @MainActor
    static var deviceName: String {
        #if os(iOS)
        UIDevice.current.name
        #else
        Host.current().localizedName ?? "Mac"
        #endif
    }

    static let sourceURL = URL(string: "https://github.com/teamofsilicons/silicon-ring")!
    static let contactEmail = "lords@teamofsilicons.com"
    static let nativeRedirectURI = "com.teamofsilicons.ring:/auth/callback"
    static let callbackScheme = "com.teamofsilicons.ring"

    /// The call a link opens: `com.teamofsilicons.ring:/call/<ringid>`, also written with `//`.
    static func ringid(fromLink url: URL) -> String? {
        guard url.scheme?.lowercased() == callbackScheme else { return nil }
        let parts = ([url.host(percentEncoded: false)].compactMap { $0 } + url.pathComponents).filter { !$0.isEmpty && $0 != "/" }
        guard parts.count == 2, parts[0] == "call",
              parts[1].allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "_" || $0 == "-") }) else { return nil }
        return parts[1]
    }
}
