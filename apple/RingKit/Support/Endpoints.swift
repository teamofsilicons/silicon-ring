import Foundation

/// Every teamofsilicons.com address the app uses. Nothing else in `apple/` spells one out.
///
/// `backend.ring.teamofsilicons.com` is Ring's server, which the app calls. The others are pages a
/// person opens; the server names them in `/v1/meta`, so a copy of Ring run by another company
/// only needs its server's address here, and these are for until it has answered.
enum Endpoints {
    static let ringBackend = URL(string: "https://backend.ring.teamofsilicons.com")!
    static let ringPages = URL(string: "https://ring.teamofsilicons.com")!
    static let accountsPages = URL(string: "https://accounts.teamofsilicons.com")!
}

/// Which Ring server this app talks to. The first of these that is set: the launch argument
/// `-ring-backend-url URL` and `SILICON_RING_BACKEND_URL`, on the Mac only;
/// the server saved in Settings; the default. iOS can start the app for a call with neither
/// arguments nor environment, which would sign it out, so there they do not count.
enum ServerConfig {
    #if DEBUG
    /// Debug builds default to localhost, or `RING_DEV_BACKEND_URL` when set in build settings.
    static let defaultURL: URL = {
        if let raw = Bundle.main.object(forInfoDictionaryKey: "RingDevBackendURL") as? String,
           let url = normalize(raw) {
            return url
        }
        return URL(string: "http://127.0.0.1:8765")!
    }()
    // A server left behind by a Debug build on the same device must not strand a Release one.
    private static let savedKey = "ring.server.override"
    #else
    static let defaultURL = Endpoints.ringBackend
    private static let savedKey = "ring-backend-url"
    #endif

    /// The server saved in Settings.
    static var saved: URL? {
        get { UserDefaults.standard.string(forKey: savedKey).flatMap(normalize) }
        set {
            if let newValue {
                UserDefaults.standard.set(newValue.absoluteString, forKey: savedKey)
            } else {
                UserDefaults.standard.removeObject(forKey: savedKey)
            }
        }
    }

    #if os(macOS)
    private static let launched: URL? = {
        let arguments = UserDefaults.standard.volatileDomain(forName: UserDefaults.argumentDomain)
        let environment = ProcessInfo.processInfo.environment
        return [arguments["ring-backend-url"] as? String, environment["SILICON_RING_BACKEND_URL"]]
            .lazy.compactMap { $0.flatMap(normalize) }.first
    }()
    #else
    private static let launched: URL? = nil
    #endif

    static var current: URL { launched ?? saved ?? defaultURL }

    /// The origin of `text`: `https`, or `http` to this device. A session token is sent there, so a
    /// Release build takes no other `http`; Debug builds do, for a server on the network.
    static func normalize(_ text: String) -> URL? {
        guard var components = URLComponents(string: text.trimmingCharacters(in: .whitespacesAndNewlines)),
              let scheme = components.scheme?.lowercased(), let host = components.host, !host.isEmpty,
              scheme == "https" || (scheme == "http" && allowsPlainHTTP(to: host)) else { return nil }
        components.user = nil
        components.password = nil
        components.path = ""
        components.query = nil
        components.fragment = nil
        return components.url
    }

    private static func allowsPlainHTTP(to host: String) -> Bool {
        #if DEBUG
        true
        #else
        ["localhost", "127.0.0.1", "::1", "[::1]"].contains(host.lowercased())
        #endif
    }

    static func webSocketURL(for base: URL) -> URL? {
        guard var components = URLComponents(url: base, resolvingAgainstBaseURL: false) else { return nil }
        components.scheme = components.scheme == "https" ? "wss" : "ws"
        components.path = "/v1/ws"
        return components.url
    }
}
