import CryptoKit
import Foundation

/// The way to one paired Mac from any network, without an account: tailcat, an
/// encrypted tunnel that is direct where the networks allow it and relayed
/// where they do not (`tailnet/phone`). It opens a port on this phone's
/// loopback that leads to the Mac's daemon. The Mac lets in only keys it put
/// on its list when they paired.
///
/// One per Mac and shared by every client of it: a second tunnel with the same
/// key would take the relay away from the first.
actor TailcatRoute {
    /// The base URL the Mac is saved under.
    nonisolated let base: URL
    private var port: Int32 = 0
    /// What the open tunnel leads to.
    private var openAddress: String?
    private var opening: Task<URL?, Never>?
    /// From a QR code, until the pairing it belongs to succeeds.
    private var offered: String?
    /// The last code led to a Mac that is not the one saved here.
    private(set) var foundAnotherMac = false

    private static let all = LockedState<[String: TailcatRoute]>(initialState: [:])

    /// The route of the Mac saved under `base`; nil for this iPhone itself.
    static func of(_ base: URL) -> TailcatRoute? {
        guard !DeviceStore.isThisPhone(base.absoluteString) else { return nil }
        return all.withLock { routes in
            if let known = routes[base.absoluteString] { return known }
            let route = TailcatRoute(base: base)
            routes[base.absoluteString] = route
            return route
        }
    }

    private init(base: URL) { self.base = base }

    static func addressAccount(_ base: String) -> String { "tailcat:" + base }
    static func keyAccount(_ base: String) -> String { "tailcat-key:" + base }

    /// Whether `text` can be an address: checked before it is kept or shown.
    static func isAddress(_ text: String) -> Bool {
        text.hasPrefix("tc") && (20...1024).contains(text.utf8.count)
            && text.utf8.allSatisfy { ($0 >= 48 && $0 <= 57) || ($0 >= 65 && $0 <= 90) || ($0 >= 97 && $0 <= 122) || $0 == 45 || $0 == 95 }
    }

    /// Is there anywhere to go at all?
    var known: Bool { offered != nil || savedAddress != nil }

    private var savedAddress: String? { Keychain.password(for: Self.addressAccount(base.absoluteString)) }

    /// This phone's private key for this Mac, made on first use.
    private var key: String? {
        let account = Self.keyAccount(base.absoluteString)
        if let saved = Keychain.password(for: account) { return saved }
        guard let made = Self.take(ipu_tailcat_new_key()) else { return nil }
        Keychain.save(password: made, for: account)
        // Read back: with the Keychain locked the key would be lost, and the
        // Mac would have the wrong one on its list.
        return Keychain.password(for: account)
    }

    /// What the Mac puts on its list.
    var publicKey: String? { key.flatMap { Self.take(ipu_tailcat_public_key($0)) } }

    private static func take(_ text: UnsafeMutablePointer<CChar>?) -> String? {
        guard let text else { return nil }
        defer { ipu_tailcat_free(text) }
        return String(cString: text)
    }

    /// A QR code named this address. It counts for the pairing now under way.
    func offer(_ address: String?) {
        offered = address.flatMap { Self.isAddress($0) ? $0 : nil }
        foundAnotherMac = false
    }

    /// The Mac itself said, in an authenticated answer, where it is.
    func learn(_ address: String) {
        guard Self.isAddress(address) else { return }
        offered = nil
        if savedAddress != address { Keychain.save(password: address, for: Self.addressAccount(base.absoluteString)) }
    }

    /// The tunnel's base URL, opened if need be, or nil when the Mac does not
    /// answer there. The address holds the Mac's public key, so the one the Mac
    /// gave us can only lead to it. An address from a QR code can be anybody's:
    /// where a Mac was paired before, it must show it holds `proof`, or a
    /// forged code would put another computer in the place of that Mac.
    func open(proof: Data?) async -> URL? {
        if let opening { return await opening.value }
        let task = Task { await reach(proof: proof) }
        opening = task
        defer { opening = nil }
        return await task.value
    }

    private func reach(proof: Data?) async -> URL? {
        guard let key else { return nil }
        let saved = savedAddress
        if let offered, offered != saved {
            if let url = await reach(offered, key: key, proof: proof) { return url }
        }
        guard let saved else { return nil }
        return await reach(saved, key: key, proof: nil)
    }

    private func reach(_ address: String, key: String, proof: Data?) async -> URL? {
        if port != 0, openAddress == address, await answers(port, proof: proof) { return url(port) }
        shut()
        let new = await withCheckedContinuation { done in
            DispatchQueue.global(qos: .userInitiated).async {
                done.resume(returning: ipu_tailcat_open(address, key, 12_000))
            }
        }
        guard new != 0 else { return nil }
        guard await answers(new, proof: proof) else {
            if proof != nil, await answers(new, proof: nil) {
                foundAnotherMac = true
                offered = nil
            }
            Self.close(new)
            return nil
        }
        port = new
        openAddress = address
        return url(new)
    }

    private func url(_ port: Int32) -> URL? {
        var parts = URLComponents()
        parts.scheme = "http"
        parts.host = "127.0.0.1"
        parts.port = Int(port)
        parts.path = base.path == "/" ? "" : base.path
        return parts.url
    }

    private func answers(_ port: Int32, proof: Data?) async -> Bool {
        guard let url = url(port) else { return false }
        return await DaemonClient.proves(url, key: proof, session: Self.session)
    }

    private static let session: URLSession = {
        let config = URLSessionConfiguration.ephemeral
        config.httpShouldSetCookies = false
        config.httpCookieAcceptPolicy = .never
        config.timeoutIntervalForRequest = 5
        config.waitsForConnectivity = false
        return URLSession(configuration: config)
    }()

    private func shut() {
        if port != 0 { Self.close(port) }
        port = 0
        openAddress = nil
    }

    /// Closing waits for the connections in it, so never on this actor.
    private static func close(_ port: Int32) {
        DispatchQueue.global(qos: .utility).async { ipu_tailcat_close(port) }
    }

    /// The Mac was removed or moved to another address.
    static func forget(_ base: String) {
        Keychain.delete(for: addressAccount(base))
        Keychain.delete(for: keyAccount(base))
        drop(base)
    }

    static func drop(_ base: String) {
        let route = all.withLock { $0.removeValue(forKey: base) }
        if let route { Task { await route.end() } }
    }

    private func end() {
        offered = nil
        shut()
    }
}
