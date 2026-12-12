import AuthenticationServices
import CryptoKit
import Foundation
import Security
import SwiftUI
import UIKit

// Signing in (optional). A signed-in phone lists the person's other devices
// from the relay's account directory: phones offering their screen, and Macs
// running iphone-use, so neither needs a QR code. See docs/design/accounts.md.
//
// Everything about the identity provider comes from the relay
// (`/.well-known/iphone-use`), so a self-hosted setup only changes the relay
// address. Tokens stay in this app's Keychain: the broadcast extension never
// sees them, and only this app refreshes them (the provider revokes the whole
// session when a rotated refresh token is used twice).

/// What the relay says about signing in.
struct AccountServer: Codable, Equatable, Sendable {
    var relay: URL
    var issuer: String
    var clientID: String
    var scopes: String
    var authorizationEndpoint: URL
    var tokenEndpoint: URL
    var revocationEndpoint: URL?
    var accountURL: URL?
    var deleteURL: URL?

    static let redirectURI = "iphoneuse://oauth/callback"
    static let callbackScheme = "iphoneuse"

    /// Parses `/.well-known/iphone-use`; nil when accounts are off there.
    static func parse(_ data: Data, relay: URL) -> AccountServer? {
        guard let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let a = root["accounts"] as? [String: Any],
              let issuer = a["issuer"] as? String,
              let client = a["app_client_id"] as? String, !client.isEmpty,
              let authorize = (a["authorization_endpoint"] as? String).flatMap(URL.init(string:)),
              let token = (a["token_endpoint"] as? String).flatMap(URL.init(string:)) else { return nil }
        func url(_ key: String) -> URL? { (a[key] as? String).flatMap(URL.init(string:)) }
        guard let issuerURL = URL(string: issuer) else { return nil }
        let endpoints = [relay, issuerURL, authorize, token] + [
            url("revocation_endpoint"), url("account_url"), url("account_delete_url")
        ].compactMap { $0 }
        guard endpoints.allSatisfy({ endpoint in
            endpoint.scheme?.lowercased() == "https" && endpoint.host?.isEmpty == false &&
                endpoint.user == nil && endpoint.password == nil
        }) else { return nil }
        return AccountServer(relay: relay, issuer: issuer, clientID: client,
                             scopes: (a["scopes"] as? String) ?? "openid profile email",
                             authorizationEndpoint: authorize, tokenEndpoint: token,
                             revocationEndpoint: url("revocation_endpoint"),
                             accountURL: url("account_url"), deleteURL: url("account_delete_url"))
    }
}

/// The signed-in session, kept in the Keychain as JSON.
struct AccountSession: Codable, Equatable, Sendable {
    var server: AccountServer
    var accessToken: String
    var accessExpiry: Date
    var refreshToken: String
    var sub: String
    var name: String?
    var email: String?

    var displayName: String {
        if let name, !name.isEmpty { return name }
        if let email, !email.isEmpty { return email }
        return String(localized: "已登录")
    }

    func needsRefresh(now: Date = Date()) -> Bool { accessExpiry.timeIntervalSince(now) < 60 }
}

/// One entry of the account directory.
struct AccountDevice: Codable, Identifiable, Equatable, Sendable {
    struct URLs: Codable, Equatable, Sendable {
        var relay: String?
        var `public`: String?
        var lan: [String]?
    }

    struct Offer: Codable, Equatable, Sendable {
        var relay: String
        var tunnel: String
        var epk: String
        var expiresAt: Double
    }

    var id: String
    var kind: String
    var name: String
    var model: String?
    var os: String?
    var appVersion: String?
    var urls: URLs?
    var share: Offer?
    var updatedAt: Double
    var createdAt: Double

    var isDaemon: Bool { kind == "mac" || kind == "phone-daemon" }
    var symbol: String {
        switch kind {
        case "mac": return "laptopcomputer"
        case "ipad": return "ipad"
        default: return "iphone"
        }
    }

    /// The share offer, if it is still open.
    func openOffer(now: Date = Date()) -> Offer? {
        guard let share, share.expiresAt > now.timeIntervalSince1970 else { return nil }
        return share
    }

    /// Where to reach this daemon, most reachable first: the person's own
    /// public address, the relay tunnel, then the LAN (the app finds the LAN
    /// on its own after pairing through either of the first two).
    var daemonAddresses: [URL] {
        var out: [URL] = []
        for text in [urls?.public, urls?.relay].compactMap({ $0 }) + (urls?.lan ?? []) {
            if let url = URL(string: text), !out.contains(url) { out.append(url) }
        }
        return out
    }

    /// The addresses the account's token may be sent to: HTTPS only. A LAN
    /// address is plain HTTP, and on another network the same private IP can
    /// be someone else's machine.
    var accountPairAddresses: [URL] { daemonAddresses.filter { $0.scheme?.lowercased() == "https" } }

    static func decodeList(_ data: Data) -> [AccountDevice]? {
        struct List: Decodable { var devices: [AccountDevice] }
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try? decoder.decode(List.self, from: data).devices
    }
}

enum AccountError: LocalizedError, Equatable {
    case accountsOff
    case cancelled
    case signedOut
    case rejected(String)
    /// The refresh token no longer works (invalid_grant): signed out.
    case grantRevoked
    case network(String)

    var errorDescription: String? {
        switch self {
        case .accountsOff: return String(localized: "这个服务器没有开启账号登录。")
        case .cancelled: return nil
        case .signedOut, .grantRevoked: return String(localized: "登录已失效，请重新登录。")
        case let .rejected(text): return text
        case let .network(text): return String(localized: "网络请求失败：\(text)")
        }
    }
}

/// JWT payload claims, unverified (the token came straight from the token
/// endpoint over TLS; the relay and the daemon verify signatures themselves).
enum JWTClaims {
    static func decode(_ token: String) -> [String: Any]? {
        let parts = token.split(separator: ".")
        guard parts.count >= 2, let data = Data(shareBase64URL: String(parts[1])) else { return nil }
        return try? JSONSerialization.jsonObject(with: data) as? [String: Any]
    }
}

enum AccountPKCE {
    static func verifier() -> String { shareRandomBytes(48).shareBase64URL }
    static func challenge(_ verifier: String) -> String { Data(SHA256.hash(data: Data(verifier.utf8))).shareBase64URL }

    static func authorizeURL(_ server: AccountServer, state: String, verifier: String) -> URL? {
        guard var c = URLComponents(url: server.authorizationEndpoint, resolvingAgainstBaseURL: false) else { return nil }
        c.queryItems = (c.queryItems ?? []) + [
            URLQueryItem(name: "response_type", value: "code"),
            URLQueryItem(name: "client_id", value: server.clientID),
            URLQueryItem(name: "redirect_uri", value: AccountServer.redirectURI),
            URLQueryItem(name: "scope", value: server.scopes),
            URLQueryItem(name: "state", value: state),
            URLQueryItem(name: "code_challenge", value: challenge(verifier)),
            URLQueryItem(name: "code_challenge_method", value: "S256"),
        ]
        return c.url
    }

    /// The code from `iphoneuse://oauth/callback?code=…&state=…`.
    static func code(from callback: URL, state: String) throws -> String {
        let items = URLComponents(url: callback, resolvingAgainstBaseURL: false)?.queryItems ?? []
        func value(_ name: String) -> String? { items.first(where: { $0.name == name })?.value }
        if let error = value("error") { throw AccountError.rejected(value("error_description") ?? error) }
        guard value("state") == state else { throw AccountError.rejected(String(localized: "登录回调不匹配，请重试。")) }
        guard let code = value("code"), !code.isEmpty else { throw AccountError.rejected(String(localized: "登录没有完成，请重试。")) }
        return code
    }
}

/// The browser step of signing in.
@MainActor
final class AccountWebAuth: NSObject, ASWebAuthenticationPresentationContextProviding {
    private var session: ASWebAuthenticationSession?

    func authorize(_ url: URL) async throws -> URL {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<URL, Error>) in
            let completion: @Sendable (URL?, (any Error)?) -> Void = { callback, error in
                if let callback {
                    continuation.resume(returning: callback)
                } else if let error = error as? ASWebAuthenticationSessionError, error.code == .canceledLogin {
                    continuation.resume(throwing: AccountError.cancelled)
                } else {
                    continuation.resume(throwing: AccountError.rejected(error?.localizedDescription ?? String(localized: "无法打开登录页面。")))
                }
            }
            let session: ASWebAuthenticationSession
            if #available(iOS 17.4, *) {
                session = ASWebAuthenticationSession(url: url, callback: .customScheme(AccountServer.callbackScheme),
                                                     completionHandler: completion)
            } else {
                session = ASWebAuthenticationSession(url: url, callbackURLScheme: AccountServer.callbackScheme,
                                                     completionHandler: completion)
            }
            session.presentationContextProvider = self
            // Reuse an account already signed in in Safari.
            session.prefersEphemeralWebBrowserSession = false
            self.session = session
            if !session.start() {
                continuation.resume(throwing: AccountError.rejected(String(localized: "无法打开登录页面。")))
            }
        }
    }

    nonisolated func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        MainActor.assumeIsolated {
            let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
            let scene = scenes.first(where: { $0.activationState == .foregroundActive }) ?? scenes.first
            if let window = scene?.keyWindow ?? scene?.windows.first { return window }
            return ASPresentationAnchor(windowScene: scene!)
        }
    }
}

@MainActor
final class AccountModel: ObservableObject {
    static let shared = AccountModel()

    @Published private(set) var session: AccountSession?
    @Published private(set) var devices: [AccountDevice] = []
    @Published private(set) var busy = false
    @Published var problem: String?
    /// The relay that also answers for accounts. Self-hosted: your own relay.
    @Published var serverAddress: String {
        didSet { UserDefaults.standard.set(serverAddress, forKey: "account.relay") }
    }
    /// How this phone appears on the person's other devices.
    @Published var deviceName: String {
        didSet { UserDefaults.standard.set(deviceName, forKey: "account.deviceName") }
    }
    /// Stable per install; the directory key of this phone.
    let deviceID: String

    private static let keychainAccount = "account.session"
    private let web = AccountWebAuth()
    private var refreshing: Task<AccountSession, Error>?
    private var publishedOffer: String?

    init() {
        let defaults = UserDefaults.standard
        serverAddress = defaults.string(forKey: "account.relay") ?? ShareConstants.defaultRelay.absoluteString
        deviceName = defaults.string(forKey: "account.deviceName") ?? UIDevice.current.name
        if let id = defaults.string(forKey: "account.deviceID") {
            deviceID = id
        } else {
            deviceID = shareRandomHex(16)
            defaults.set(deviceID, forKey: "account.deviceID")
        }
        if let text = Keychain.password(for: Self.keychainAccount),
           let saved = try? JSONDecoder().decode(AccountSession.self, from: Data(text.utf8)) {
            session = saved
        }
    }

    var signedIn: Bool { session != nil }
    var otherDevices: [AccountDevice] { devices.filter { $0.id != deviceID } }
    var daemons: [AccountDevice] { otherDevices.filter(\.isDaemon) }
    var shareOffers: [AccountDevice] { otherDevices.filter { $0.openOffer() != nil } }

    // MARK: signing in and out

    func signIn() async {
        guard !busy else { return }
        busy = true
        problem = nil
        defer { busy = false }
        do {
            guard let relay = AddressInput.relayURL(serverAddress) else {
                throw AccountError.rejected(String(localized: "服务器地址格式不对。"))
            }
            let server = try await Self.discover(relay)
            let verifier = AccountPKCE.verifier()
            let state = shareRandomHex(16)
            guard let url = AccountPKCE.authorizeURL(server, state: state, verifier: verifier) else {
                throw AccountError.rejected(String(localized: "登录地址不对。"))
            }
            let callback = try await web.authorize(url)
            let code = try AccountPKCE.code(from: callback, state: state)
            let fresh = try await Self.token(server, [
                "grant_type": "authorization_code", "code": code, "redirect_uri": AccountServer.redirectURI,
                "client_id": server.clientID, "code_verifier": verifier,
            ], previous: nil)
            store(fresh)
            await registerThisDevice()
            await refreshDevices()
        } catch AccountError.cancelled {
            return
        } catch {
            problem = error.localizedDescription
        }
    }

    /// Removes this phone from the directory, revokes the refresh token and
    /// forgets the session.
    func signOut() async {
        guard let current = session else { return }
        busy = true
        defer { busy = false }
        _ = try? await api("DELETE", "/v1/devices/" + deviceID)
        if let revoke = current.server.revocationEndpoint {
            _ = try? await Self.form(revoke, ["token": current.refreshToken, "token_type_hint": "refresh_token",
                                               "client_id": current.server.clientID])
        }
        forget()
    }

    /// Deletes the account at the identity provider, then its directory.
    /// Returns false (with `problem` set) when the provider refused.
    func deleteAccount() async -> Bool {
        guard let current = session else { return false }
        busy = true
        problem = nil
        defer { busy = false }
        guard let deleteURL = current.server.deleteURL else {
            problem = String(localized: "这个服务器不支持在 App 里删除账号，请在账号页面删除。")
            return false
        }
        do {
            let token = try await accessToken()
            var request = URLRequest(url: deleteURL)
            request.httpMethod = "DELETE"
            request.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
            let (data, response) = try await URLSession.shared.data(for: request, delegate: NoRedirect())
            let status = (response as? HTTPURLResponse)?.statusCode ?? 0
            guard (200..<300).contains(status) else {
                let message = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])
                    .flatMap { ($0["statusMessage"] ?? $0["error_description"] ?? $0["message"]) as? String }
                problem = message ?? String(localized: "删除失败（\(status)）。")
                return false
            }
            // The access token still verifies until it expires: clear the directory with it.
            _ = try? await api("DELETE", "/v1/devices", token: token)
            forget()
            return true
        } catch {
            problem = error.localizedDescription
            return false
        }
    }

    private func forget() {
        Keychain.delete(for: Self.keychainAccount)
        session = nil
        devices = []
        publishedOffer = nil
    }

    private func store(_ fresh: AccountSession) {
        session = fresh
        if let data = try? JSONEncoder().encode(fresh) {
            Keychain.save(password: String(decoding: data, as: UTF8.self), for: Self.keychainAccount)
        }
    }

    // MARK: tokens

    /// A valid access token, refreshed when it is about to run out. One
    /// refresh at a time: two would reuse the same refresh token.
    func accessToken(forceRefresh: Bool = false) async throws -> String {
        guard let current = session else { throw AccountError.signedOut }
        if !forceRefresh, !current.needsRefresh() { return current.accessToken }
        if let refreshing { return try await refreshing.value.accessToken }
        let task = Task { () throws -> AccountSession in
            try await Self.token(current.server, [
                "grant_type": "refresh_token", "refresh_token": current.refreshToken, "client_id": current.server.clientID,
            ], previous: current)
        }
        refreshing = task
        defer { refreshing = nil }
        do {
            let fresh = try await task.value
            store(fresh)
            return fresh.accessToken
        } catch AccountError.grantRevoked {
            // The session is gone (signed out elsewhere, revoked). Anything
            // else (rate limited, server trouble) keeps the session.
            forget()
            problem = AccountError.signedOut.errorDescription
            throw AccountError.signedOut
        }
    }

    // MARK: directory

    func refreshDevices() async {
        guard signedIn else { return }
        do {
            let (status, data) = try await api("GET", "/v1/devices")
            if status == 200, let list = AccountDevice.decodeList(data) { devices = list }
        } catch {
            // Keep the last list; the next refresh tries again.
        }
    }

    /// Puts (or updates) this phone in the directory.
    func registerThisDevice() async {
        guard signedIn else { return }
        var body: [String: Any] = [
            "kind": UIDevice.current.userInterfaceIdiom == .pad ? "ipad" : "iphone",
            "name": String(deviceName.trimmingCharacters(in: .whitespacesAndNewlines).prefix(64)).ifEmpty("iPhone"),
            "model": Self.modelIdentifier,
            "os": "iOS " + UIDevice.current.systemVersion,
        ]
        if let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String { body["app_version"] = version }
        // PUT replaces the record: keep an open share offer in it.
        if let offer = devices.first(where: { $0.id == deviceID })?.openOffer() {
            body["share"] = ["relay": offer.relay, "tunnel": offer.tunnel, "epk": offer.epk, "expires_at": offer.expiresAt]
        }
        _ = try? await api("PUT", "/v1/devices/" + deviceID, body: body)
    }

    func remove(_ device: AccountDevice) async {
        _ = try? await api("DELETE", "/v1/devices/" + device.id)
        devices.removeAll { $0.id == device.id }
    }

    /// Offers this phone's screen to the person's other devices.
    func publishShareOffer(_ record: ShareRecord) async {
        guard signedIn, let epk = record.offerPublicKey else { return }
        publishedOffer = record.id
        let expires = record.createdAt.addingTimeInterval(ShareConstants.inviteLifetime).timeIntervalSince1970
        let offer: [String: Any] = ["relay": record.relay.absoluteString, "tunnel": record.id, "epk": epk, "expires_at": Int(expires)]
        let (status, _) = (try? await api("PATCH", "/v1/devices/" + deviceID, body: ["share": offer])) ?? (0, Data())
        if status == 404 {
            await registerThisDevice()
            _ = try? await api("PATCH", "/v1/devices/" + deviceID, body: ["share": offer])
        }
    }

    /// Withdraws the offer (a viewer took it, or the share ended).
    func clearShareOffer(for recordID: String) async {
        guard publishedOffer == recordID else { return }
        publishedOffer = nil
        _ = try? await api("PATCH", "/v1/devices/" + deviceID, body: ["share": NSNull()])
    }

    /// The invite for another device's offer, and the key to send with it.
    func invite(for device: AccountDevice) -> ShareInviteItem? {
        guard let offer = device.openOffer(), let relay = URL(string: offer.relay),
              let agreed = ShareAccountKey.viewer(offerPublic: offer.epk, tunnel: offer.tunnel) else { return nil }
        return ShareInviteItem(invite: ShareInvite(relay: relay, id: offer.tunnel, secret: agreed.secret, sharerName: device.name),
                               epk: agreed.publicKey)
    }

    // MARK: HTTP

    @discardableResult
    func api(_ method: String, _ path: String, body: [String: Any]? = nil, token: String? = nil) async throws -> (Int, Data) {
        guard let server = session?.server else { throw AccountError.signedOut }
        func send(_ token: String) async throws -> (Int, Data) {
            var request = URLRequest(url: server.relay.appendingPathComponent(String(path.dropFirst())))
            request.httpMethod = method
            request.timeoutInterval = 20
            request.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
            if let body {
                request.httpBody = try JSONSerialization.data(withJSONObject: body)
                request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            }
            do {
                let (data, response) = try await URLSession.shared.data(for: request, delegate: NoRedirect())
                return ((response as? HTTPURLResponse)?.statusCode ?? 0, data)
            } catch {
                throw AccountError.network(error.localizedDescription)
            }
        }
        if let token { return try await send(token) }
        let result = try await send(try await accessToken())
        guard result.0 == 401 else { return result }
        return try await send(try await accessToken(forceRefresh: true))
    }

    static func discover(_ relay: URL) async throws -> AccountServer {
        let url = relay.appendingPathComponent(".well-known/iphone-use")
        let data: Data
        let status: Int
        do {
            let (body, response) = try await URLSession.shared.data(from: url, delegate: NoRedirect())
            data = body
            status = (response as? HTTPURLResponse)?.statusCode ?? 0
        } catch {
            throw AccountError.network(error.localizedDescription)
        }
        guard status == 200 else {
            throw status == 404 ? AccountError.accountsOff : AccountError.network("HTTP \(status)")
        }
        guard let server = AccountServer.parse(data, relay: relay) else { throw AccountError.accountsOff }
        return server
    }

    static func form(_ url: URL, _ fields: [String: String]) async throws -> (Int, Data) {
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.timeoutInterval = 20
        request.setValue("application/x-www-form-urlencoded", forHTTPHeaderField: "Content-Type")
        var c = URLComponents()
        c.queryItems = fields.map { URLQueryItem(name: $0.key, value: $0.value) }
        request.httpBody = (c.percentEncodedQuery ?? "").replacingOccurrences(of: "+", with: "%2B").data(using: .utf8)
        do {
            let (data, response) = try await URLSession.shared.data(for: request, delegate: NoRedirect())
            return ((response as? HTTPURLResponse)?.statusCode ?? 0, data)
        } catch {
            throw AccountError.network(error.localizedDescription)
        }
    }

    /// Calls the token endpoint. `AccountError.rejected` means the grant was
    /// refused (a refresh token that no longer works).
    static func token(_ server: AccountServer, _ fields: [String: String], previous: AccountSession?) async throws -> AccountSession {
        let (status, data) = try await form(server.tokenEndpoint, fields)
        let json = (try? JSONSerialization.jsonObject(with: data) as? [String: Any]) ?? [:]
        guard status == 200, let access = json["access_token"] as? String else {
            if json["error"] as? String == "invalid_grant", fields["grant_type"] == "refresh_token" {
                throw AccountError.grantRevoked
            }
            if (400..<500).contains(status) {
                throw AccountError.rejected((json["error_description"] as? String) ?? (json["error"] as? String) ?? "HTTP \(status)")
            }
            throw AccountError.network("HTTP \(status)")
        }
        let claims = JWTClaims.decode((json["id_token"] as? String) ?? access) ?? JWTClaims.decode(access) ?? [:]
        let accessClaims = JWTClaims.decode(access) ?? [:]
        let lifetime = (json["expires_in"] as? Double) ?? (json["expires_in"] as? Int).map(Double.init) ?? 300
        guard let sub = (claims["sub"] as? String) ?? (accessClaims["sub"] as? String) ?? previous?.sub else {
            throw AccountError.rejected(String(localized: "登录服务没有返回账号。"))
        }
        return AccountSession(server: server, accessToken: access, accessExpiry: Date().addingTimeInterval(lifetime),
                              refreshToken: (json["refresh_token"] as? String) ?? previous?.refreshToken ?? "",
                              sub: sub,
                              name: (claims["name"] as? String) ?? previous?.name,
                              email: (claims["email"] as? String) ?? previous?.email)
    }

    static var modelIdentifier: String {
        var info = utsname()
        uname(&info)
        return withUnsafeBytes(of: &info.machine) { raw in
            String(decoding: raw.prefix(while: { $0 != 0 }), as: UTF8.self)
        }
    }
}

private extension String {
    func ifEmpty(_ fallback: String) -> String { isEmpty ? fallback : self }
}
