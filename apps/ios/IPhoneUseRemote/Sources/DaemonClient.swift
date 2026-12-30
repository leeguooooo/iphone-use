import CryptoKit
import Foundation
import os

/// What `/agent/status` says about the phone, reduced to what the remote needs.
struct PhoneStatus: Decodable, Equatable, Sendable {
    var deviceState: String
    var drivable: Bool
    var released: Bool
    var reconnecting: Bool
    var releasing: Bool
    var humanHandoff: Bool
    var locked: Bool?
    var hint: String
    /// What a person should do now, in the device language (`next_step`);
    /// empty when nothing is needed or the daemon predates it.
    var nextStep: String
    var setupBlockedOn: String
    var recoveryOwner: String
    var version: String
    /// The app on screen hides it from capture; the picture is blank and
    /// `/agent/screenshot` answers with a wireframe of its accessibility tree.
    var captureRedacted: Bool
    /// The device service is starting because the daemon warmed it up ahead
    /// of use (`warming`), not because someone asked.
    var warming: Bool
    /// Who holds the owner lease (`X-Phone-Owner`), while it is live.
    var owner: String?
    var ownerLeaseRemainingSecs: Int
    /// Passcode + Auto-Lock: whether the phone locks on its own when idle
    /// (`lock_readiness`); nil from a daemon that predates it.
    var lockReadiness: LockReadiness?
    /// Which phone this is (`device`); nil from a daemon that predates it or
    /// before it has read the phone once.
    var device: PhoneIdentity?
    /// How the Mac reaches the phone: `usb`, `wifi`, `wifi-tunnel` (empty
    /// from older daemons).
    var transport: String
    /// The Mac's round trip to the phone's runner, in milliseconds.
    var phoneRttMs: Int?

    /// Another session (an agent, the web page, a schedule) holds this
    /// phone's lease: a gesture from here would be refused with 409.
    var ownedByOther: Bool {
        guard let owner, !owner.isEmpty, ownerLeaseRemainingSecs > 0 else { return false }
        return owner != DaemonClient.ownerName
    }

    /// An agent, not a person's viewer (this app, a `/phone` browser), holds
    /// the lease. Gestures from here still go through (#522): the daemon makes
    /// the agent wait a few seconds after each one, so this is only shown.
    var agentOperating: Bool {
        guard ownedByOther, let owner else { return false }
        let browser = owner.hasPrefix("web-") && owner.count == 16
            && owner.dropFirst(4).allSatisfy { $0.isHexDigit && !$0.isUppercase }
        return !browser
    }

    enum CodingKeys: String, CodingKey {
        case deviceState = "device_state"
        case drivable, released, reconnecting, releasing
        case humanHandoff = "human_handoff"
        case locked = "runner_locked"
        case hint
        case nextStep = "next_step"
        case setupBlockedOn = "setup_blocked_on"
        case recoveryOwner = "recovery_owner"
        case version
        case captureRedacted = "capture_redacted"
        case warming
        case owner
        case ownerLeaseRemainingSecs = "owner_lease_remaining_secs"
        case lockReadiness = "lock_readiness"
        case device
        case transport
        case phoneRttMs = "runner_rtt_ms"
        // The same fields from daemons before v0.20 (runner named after WebDriverAgent).
        case preRenameLocked = "wda_locked"
        case preRenamePhoneRttMs = "wda_rtt_ms"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        deviceState = try c.decodeIfPresent(String.self, forKey: .deviceState) ?? "offline"
        drivable = try c.decodeIfPresent(Bool.self, forKey: .drivable) ?? false
        released = try c.decodeIfPresent(Bool.self, forKey: .released) ?? false
        reconnecting = try c.decodeIfPresent(Bool.self, forKey: .reconnecting) ?? false
        releasing = try c.decodeIfPresent(Bool.self, forKey: .releasing) ?? false
        humanHandoff = try c.decodeIfPresent(Bool.self, forKey: .humanHandoff) ?? false
        locked = try c.decodeIfPresent(Bool.self, forKey: .locked)
            ?? c.decodeIfPresent(Bool.self, forKey: .preRenameLocked)
        hint = try c.decodeIfPresent(String.self, forKey: .hint) ?? ""
        let steps = try c.decodeIfPresent([String: String].self, forKey: .nextStep) ?? [:]
        nextStep = AppLanguage.pick(steps)
        setupBlockedOn = try c.decodeIfPresent(String.self, forKey: .setupBlockedOn) ?? ""
        recoveryOwner = try c.decodeIfPresent(String.self, forKey: .recoveryOwner) ?? ""
        version = try c.decodeIfPresent(String.self, forKey: .version) ?? ""
        captureRedacted = try c.decodeIfPresent(Bool.self, forKey: .captureRedacted) ?? false
        warming = try c.decodeIfPresent(Bool.self, forKey: .warming) ?? false
        owner = try c.decodeIfPresent(String.self, forKey: .owner)
        ownerLeaseRemainingSecs = try c.decodeIfPresent(Int.self, forKey: .ownerLeaseRemainingSecs) ?? 0
        lockReadiness = try? c.decodeIfPresent(LockReadiness.self, forKey: .lockReadiness)
        let identity = (try? c.decodeIfPresent(PhoneIdentity.self, forKey: .device)) ?? nil
        device = identity?.label == nil ? nil : identity
        transport = (try? c.decodeIfPresent(String.self, forKey: .transport)) ?? ""
        phoneRttMs = (try? c.decodeIfPresent(Int.self, forKey: .phoneRttMs))
            ?? (try? c.decodeIfPresent(Int.self, forKey: .preRenamePhoneRttMs)) ?? nil
    }

    /// The Mac-to-phone link in a person's words.
    var transportLabel: String? {
        switch transport {
        case "usb": return String(localized: "USB 线")
        case "wifi", "wifi-tunnel": return "Wi‑Fi"
        default: return nil
        }
    }

    /// The line to show a person: the daemon's `next_step`, else (older
    /// daemons) its diagnostic `hint`.
    var personHint: String { nextStep.isEmpty ? hint : nextStep }
}

/// One gesture or command for `POST /control`, in the shape the daemon's
/// browser path accepts. Coordinates are normalized to the phone screen.
enum PhoneAction: Sendable {
    case tap(x: Double, y: Double)
    case longPress(x: Double, y: Double, durationMs: Int)
    case swipe(x1: Double, y1: Double, x2: Double, y2: Double, durationMs: Int)
    case drag(x1: Double, y1: Double, x2: Double, y2: Double, holdMs: Int, durationMs: Int)
    case text(String)
    /// A named key on the phone's keyboard: `return`, `backspace`, …
    case key(String)
    case home
    /// The system back gesture (a swipe in from the left edge).
    case back
    /// Open Spotlight search.
    case spotlight

    var json: [String: Any] {
        switch self {
        case let .tap(x, y):
            return ["type": "tap", "x": x, "y": y]
        case let .longPress(x, y, ms):
            return ["type": "longpress", "x": x, "y": y, "duration_ms": ms]
        case let .swipe(x1, y1, x2, y2, ms):
            return ["type": "swipe", "x1": x1, "y1": y1, "x2": x2, "y2": y2, "duration_ms": ms]
        case let .drag(x1, y1, x2, y2, hold, ms):
            return ["type": "drag", "x1": x1, "y1": y1, "x2": x2, "y2": y2,
                    "hold_ms": hold, "duration_ms": ms]
        case let .text(text):
            return ["type": "text", "text": text]
        case let .key(name):
            return ["type": "key", "name": name]
        case .home:
            return ["type": "shortcut", "name": "home"]
        case .back:
            return ["type": "back"]
        case .spotlight:
            return ["type": "shortcut", "name": "spotlight"]
        }
    }
}

enum DaemonError: LocalizedError {
    case badAddress
    case wrongPassword
    case sessionExpired
    case pairingCodeInvalid
    case pairingRevoked
    case lockedOut
    /// Something answered that is not an iphone-use daemon.
    case notIphoneUse
    /// The daemon has no `/pair` (it predates scan-to-connect).
    case daemonTooOld
    /// The code leads to another Mac than the one saved at its address.
    case anotherMac
    /// The Mac is not signed in to this account (or refused the token).
    case accountRejected
    /// Nothing at the LAN address showed it is the Mac, so nothing was sent.
    case unproven
    /// iOS blocked the request: Local Network access is off for this app.
    case localNetworkDenied
    /// An HTTP error; the body is kept for logs and never shown.
    case http(Int, String)
    case unreachable(String)
    /// A transport error, with its code: whether a gesture may have left
    /// this device depends on it (see `DeliveryOutcome.classify(transport:)`).
    case transport(URLError.Code, String)

    /// One human sentence: what happened and what to do (never a raw body).
    var errorDescription: String? {
        let problem = ConnectProblem(self)
        return problem.sentence
    }
}

/// Talks to the iphone-use daemon with the same session cookie a browser gets
/// from `/login`. The cookie lives in this client's own URLSession storage.
///
/// Two routes reach the same daemon: the paired address (often a public
/// https tunnel) and the Mac's LAN addresses that `/pair` reports. The
/// session cookie is the daemon's own, so it is valid on both; requests go
/// to whichever route is active, and a LAN route that stops answering falls
/// back to the paired address. A Mac that offers tailcat has a third one,
/// taken when no LAN address answers (see `TailcatRoute`).
final class DaemonClient: @unchecked Sendable {
    /// The owner lease this app takes on every daemon it drives. Each daemon
    /// keeps its own lease, so driving several phones holds one per phone.
    static let ownerName = "ios-remote"

    /// The paired address: what credentials are saved under, and the route
    /// that always works.
    let publicBase: URL
    let session: URLSession
    /// `phone_session=…` from `/login`, sent by hand on every request (the
    /// video stream included) rather than trusting a cookie store.
    private(set) var cookie: String?
    /// Called (off the main actor) when a failed LAN request moved the
    /// client back to the paired address.
    var onFallback: (@Sendable () -> Void)?

    private struct Routes {
        var active: URL
        var lan: [URL]
        var lanKey: Data?
        /// There is a tunnel to this Mac (as of the last look for a route).
        /// The network changed or a request failed since `active`, a LAN
        /// address, last proved itself. Another computer may hold it now.
        var inDoubt = false
        /// Counts the doubts, so a proof begun before the latest one does not settle it.
        var doubts = 0
    }
    private let routes: LockedState<Routes>
    /// Short-fused session for route probes: a LAN address that does not
    /// answer within this is not worth using.
    private let probeSession: URLSession

    /// Where requests go now.
    var base: URL { routes.withLock { $0.active } }
    /// True while requests go straight to the Mac on the LAN.
    var onLAN: Bool { base != publicBase && !onTunnel }
    /// True while they go through tailcat, from any network.
    /// Only a tunnel is on this phone's loopback: a Mac's LAN address never is.
    var onTunnel: Bool {
        let active = base
        return tailcat != nil && active != publicBase && active.host == "127.0.0.1"
    }
    /// The Mac's tailcat route; nil for this iPhone's own daemon.
    let tailcat: TailcatRoute?
    /// Called (off the main actor) when a request found the route dead and
    /// there may be another one.
    var onLost: (@Sendable () -> Void)?
    /// A Cloudflare quick tunnel holds a streamed response until it ends, so
    /// `/agent/h264` and `/agent/mjpeg` never show a frame there; the session
    /// polls stills instead.
    var streamsBuffered: Bool {
        base.host?.lowercased().hasSuffix(".trycloudflare.com") ?? false
    }
    /// The daemon's LAN addresses (`lan_urls`), best first; empty from older daemons.
    var lanCandidates: [URL] { routes.withLock { $0.lan } }
    /// The key a LAN address must prove it holds (`lan_key`, from `/pair`)
    /// before it is sent any credential; nil from older daemons.
    var lanKey: Data? { routes.withLock { $0.lanKey } }

    init(base: URL, lanCandidates: [URL] = [], lanKey: Data? = nil,
         configuration: URLSessionConfiguration? = nil,
         probeConfiguration: URLSessionConfiguration? = nil) {
        self.publicBase = base
        tailcat = TailcatRoute.of(base)
        routes = LockedState(initialState: Routes(active: base, lan: lanCandidates, lanKey: lanKey))
        let probe = probeConfiguration ?? URLSessionConfiguration.ephemeral
        probe.httpShouldSetCookies = false
        probe.httpCookieAcceptPolicy = .never
        probe.timeoutIntervalForRequest = 0.6
        probe.timeoutIntervalForResource = 1
        probe.waitsForConnectivity = false
        probeSession = URLSession(configuration: probe)
        let config = configuration ?? URLSessionConfiguration.ephemeral
        config.httpShouldSetCookies = false
        config.httpCookieAcceptPolicy = .never
        config.timeoutIntervalForRequest = 8
        config.waitsForConnectivity = false
        // Each gesture is one small request; keep connections warm.
        config.httpMaximumConnectionsPerHost = 4
        session = URLSession(configuration: config)
    }

    /// The daemon's base URL for whatever a person typed or pasted:
    /// `192.168.1.11`, `192.168.1.11:44321`, `http://…`, `https://…`, a
    /// tunnel host, `mac.local`, with or without a page path or full-width
    /// punctuation. A bare LAN host gets the daemon's port 44321; a bare
    /// public name is a tunnel and gets https on 443.
    /// The daemon's own pages, which a pasted address may end with.
    private static let pageNames: Set<String> = ["phone", "login", "logout", "setup", "pair", "schedules"]

    static func parse(address: String) -> URL? {
        var text = AddressInput.clean(address)
        if text.isEmpty { return nil }
        let typedScheme = text.range(of: "://") != nil
        if !typedScheme { text = "http://" + text }
        guard var components = URLComponents(string: text),
              let scheme = components.scheme?.lowercased(), ["http", "https"].contains(scheme),
              let host = components.host, !host.isEmpty else { return nil }
        components.scheme = scheme
        components.host = host.lowercased()
        if !typedScheme, components.port == 443 || (components.port == nil && !AddressInput.isLocal(host: host)) {
            components.scheme = "https"
            components.port = nil
        } else if components.port == nil, scheme == "http" {
            components.port = 44321
        }
        // Keep a base path: several daemons can share one host, each under
        // its own prefix (`…/ix`, IPHONE_USE_BASE_PATH). A page name pasted
        // with the address (`…/phone`, `…/ix/login`) is not part of it.
        var segments = components.path.split(separator: "/").map(String.init)
        if let last = segments.last, pageNames.contains(last) { segments.removeLast() }
        components.path = segments.isEmpty ? "" : "/" + segments.joined(separator: "/")
        components.query = nil
        components.fragment = nil
        components.user = nil
        components.password = nil
        return components.url
    }

    /// `saved`: nobody typed it just now, so it goes only to a proven Mac.
    func login(password: String, saved: Bool = false) async throws {
        try await prepareAuthenticationRoute(saved: saved)
        var request = URLRequest(url: base.appendingPathComponent( "login"))
        request.httpMethod = "POST"
        request.setValue("application/x-www-form-urlencoded", forHTTPHeaderField: "Content-Type")
        request.setValue(base.absoluteString.trimmingCharacters(in: CharacterSet(charactersIn: "/")),
                         forHTTPHeaderField: "Origin")
        let refreshLAN = !saved && lanKey != nil
        if refreshLAN { request.setValue("1", forHTTPHeaderField: "X-IPhone-Use-Refresh-LAN") }
        var form = URLComponents()
        form.queryItems = [URLQueryItem(name: "password", value: password)]
        request.httpBody = form.percentEncodedQuery?.data(using: .utf8)
        let (data, response) = try await send(request, followRedirects: false)
        switch response.statusCode {
        case 303, 302, 200:
            try takeSessionCookie(from: response)
            if refreshLAN {
                if let encoded = response.value(forHTTPHeaderField: "X-IPhone-Use-LAN-Key"),
                   let key = Data(base64URL: encoded), key.count == 32 {
                    routes.withLock { $0.lanKey = key }
                } else if let key = lanKey, !(await Self.proves(base, key: key, session: probeSession)) {
                    // Older daemon after password rotation: require fresh pairing
                    // instead of saving credentials for an unverifiable address.
                    throw DaemonError.sessionExpired
                }
            }
        case 401:
            throw DaemonError.wrongPassword
        case 429:
            throw DaemonError.lockedOut
        case 404, 405:
            throw DaemonError.notIphoneUse
        default:
            throw DaemonError.http(response.statusCode, String(decoding: data, as: UTF8.self))
        }
    }

    /// Trade a scanned one-time code for a session. Returns the long-lived
    /// device token that renews the session later without the password.
    func pair(code: String) async throws -> String {
        let (data, response): (Data, HTTPURLResponse)
        do {
            (data, response) = try await postPair(["code": code])
        } catch {
            if await tailcat?.foundAnotherMac == true { throw DaemonError.anotherMac }
            throw error
        }
        try takeSessionCookie(from: response)
        guard let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let token = json["device_token"] as? String else {
            throw DaemonError.notIphoneUse
        }
        return token
    }

    /// Pair with the account instead of a scanned code: the daemon accepts
    /// an access token of the account it is signed in to.
    func pair(accountToken: String) async throws -> String {
        let (data, response) = try await postPair(["account_token": accountToken])
        try takeSessionCookie(from: response)
        guard let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let token = json["device_token"] as? String else {
            throw DaemonError.notIphoneUse
        }
        return token
    }

    /// Fresh session from a paired device's token. Returns the replacement
    /// token the daemon hands back (sliding renewal), or nil from older daemons.
    @discardableResult
    func renew(deviceToken: String) async throws -> String? {
        let (data, response) = try await postPair(["device_token": deviceToken])
        try takeSessionCookie(from: response)
        let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        return (json?["device_token"] as? String).flatMap { $0.isEmpty ? nil : $0 }
    }

    private func postPair(_ fields: [String: String]) async throws -> (Data, HTTPURLResponse) {
        var body = fields
        if let key = await tailcat?.publicKey { body["tailcat_key"] = key }
        let byAccount = body["account_token"] != nil
        if !byAccount { try await prepareAuthenticationRoute(saved: body["device_token"] != nil) }
        // The code's tunnel led to another Mac, which may well answer at the
        // same LAN address too: it must not take the saved one's place.
        if body["code"] != nil, await tailcat?.foundAnotherMac == true { throw DaemonError.anotherMac }
        let endpoint = byAccount ? publicBase : base
        if byAccount {
            guard endpoint.scheme?.lowercased() == "https", endpoint.host != nil,
                  endpoint.user == nil, endpoint.password == nil else { throw DaemonError.notIphoneUse }
        }
        var request = URLRequest(url: endpoint.appendingPathComponent("pair"))
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONSerialization.data(withJSONObject: body)
        let (data, response) = try await send(request, followRedirects: !byAccount, repeatable: !byAccount)
        switch response.statusCode {
        case 200:
            if let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let urls = json["lan_urls"] as? [String] {
                let lan = urls.compactMap(DaemonClient.parse(address:))
                let key = (json["lan_key"] as? String).flatMap(Data.init(base64URL:))
                routes.withLock {
                    $0.lan = lan
                    $0.lanKey = key
                }
            }
            if let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let address = json["tailcat"] as? String {
                await tailcat?.learn(address)
            }
            return (data, response)
        case 401:
            // A proxy's login page or another service's 401 is not proof
            // that this daemon revoked the pairing. Do not erase the saved
            // device token because an intermediary demanded authentication.
            let error = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["error"] as? String
            if body["code"] != nil, error == "pairing_code_invalid" {
                throw DaemonError.pairingCodeInvalid
            }
            if body["device_token"] != nil, error == "device_token_invalid" {
                throw DaemonError.pairingRevoked
            }
            if body["account_token"] != nil, error == "account_not_signed_in" || error == "account_token_invalid" {
                throw DaemonError.accountRejected
            }
            throw DaemonError.notIphoneUse
        case 429:
            throw DaemonError.lockedOut
        case 404:
            throw DaemonError.daemonTooOld
        default:
            throw DaemonError.http(response.statusCode, String(decoding: data, as: UTF8.self))
        }
    }

    private func takeSessionCookie(from response: HTTPURLResponse) throws {
        let header = response.value(forHTTPHeaderField: "Set-Cookie") ?? ""
        guard let pair = header.split(separator: ";").first.map(String.init),
              pair.hasPrefix("phone_session=") else {
            // A 200 without the daemon's cookie: some other web server.
            throw DaemonError.notIphoneUse
        }
        cookie = pair
    }

    func status() async throws -> PhoneStatus {
        let (data, response) = try await send(URLRequest(url: base.appendingPathComponent( "agent/status")))
        guard response.statusCode == 200 else {
            if response.statusCode == 401 { throw DaemonError.sessionExpired }
            if response.statusCode == 404 { throw DaemonError.notIphoneUse }
            throw DaemonError.http(response.statusCode, String(decoding: data, as: UTF8.self))
        }
        guard let status = try? JSONDecoder().decode(PhoneStatus.self, from: data) else {
            throw DaemonError.notIphoneUse
        }
        return status
    }

    /// Send one action. The daemon drops it if it cannot start within the TTL,
    /// so a gesture never lands seconds late on a screen that moved on.
    ///
    /// Answers what became of it instead of throwing, so a caller driving
    /// several phones can report each one. Never retried here: a gesture
    /// that failed on the LAN is not resent on the paired route either.
    func deliver(_ action: PhoneAction) async -> DeliveryOutcome {
        var body = action.json
        body["issued_at_ms"] = Int(Date().timeIntervalSince1970 * 1000)
        body["ttl_ms"] = 2500
        var request = URLRequest(url: base.appendingPathComponent( "control"))
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.setValue("1", forHTTPHeaderField: "X-Phone-Control")
        request.setValue(Self.ownerName, forHTTPHeaderField: "X-Phone-Owner")
        guard let encoded = try? JSONSerialization.data(withJSONObject: body) else {
            return .notSent(reason: "invalid_action")
        }
        request.httpBody = encoded
        request.timeoutInterval = 15
        do {
            let (data, response) = try await send(request)
            return DeliveryOutcome.classify(status: response.statusCode, body: data)
        } catch DaemonError.transport(let code, _) {
            return DeliveryOutcome.classify(transport: code)
        } catch DaemonError.localNetworkDenied, DaemonError.unproven {
            return .notSent(reason: "unreachable")
        } catch {
            return .outcomeUnknown
        }
    }

    /// Ask the live stream for a keyframe (the decoder lost its place).
    func requestKeyframe() async {
        var request = URLRequest(url: base.appendingPathComponent( "agent/h264/keyframe"))
        request.httpMethod = "POST"
        request.setValue("1", forHTTPHeaderField: "X-Phone-Control")
        request.timeoutInterval = 5
        _ = try? await send(request)
    }

    /// `agent` brings runner up for remote control; `human` gives the phone back
    /// to the person holding it.
    func setMode(_ mode: String) async throws {
        var request = URLRequest(url: base.appendingPathComponent( "agent/mode"))
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.setValue("1", forHTTPHeaderField: "X-Phone-Control")
        request.setValue(Self.ownerName, forHTTPHeaderField: "X-Phone-Owner")
        request.httpBody = try JSONSerialization.data(withJSONObject: ["mode": mode])
        request.timeoutInterval = 60
        let (data, response) = try await send(request)
        if response.statusCode == 401 { throw DaemonError.sessionExpired }
        guard (200..<300).contains(response.statusCode) else {
            throw DaemonError.http(response.statusCode, String(decoding: data, as: UTF8.self))
        }
    }

    /// The current screen as `/agent/screenshot` answers it, and whether that
    /// answer is the wireframe of a screen hidden from capture.
    func screenshot(maxSide: Int? = nil) async throws -> (Data, redacted: Bool) {
        let path = "agent/screenshot"
        let query = maxSide.map { [URLQueryItem(name: "max_side", value: String($0))] }
        let (data, response) = try await send(query.map { request(path, query: $0) } ?? request(path))
        if response.statusCode == 401 { throw DaemonError.sessionExpired }
        guard response.statusCode == 200 else {
            throw DaemonError.http(response.statusCode, String(decoding: data, as: UTF8.self))
        }
        return (data, response.value(forHTTPHeaderField: "X-Capture-Redacted") == "1")
    }

    func readScreenText() async throws -> String {
        guard try await status().drivable else { throw BrowserToolError.actionFailed("手机当前不可读屏，请先恢复执行服务") }
        var request = request("agent/elements"); request.timeoutInterval = 45
        let (data, response) = try await send(request)
        guard response.statusCode == 200, data.count <= 4_194_304 else { throw BrowserToolError.actionFailed("当前屏幕读取失败") }
        return try Self.screenText(data)
    }

    static func screenText(_ data: Data) throws -> String {
        guard let json = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              let rows = json["elements"] as? [[String: Any]] else { throw BrowserToolError.invalidResult }
        let visible = rows.filter { $0["visible"] as? Bool != false }
        guard !visible.contains(where: { ($0["kind"] as? String ?? "").lowercased().contains("secure") }) else {
            throw BrowserToolError.actionFailed("当前页面有私密输入区域，请在手机上查看")
        }
        var labels: [String] = [], seen = Set<String>()
        for row in visible {
            let kind = (row["kind"] as? String ?? "").lowercased()
            guard !kind.contains("textfield"), !kind.contains("textview"),
                  let label = row["label"] as? String else { continue }
            let text = String(label.trimmingCharacters(in: .whitespacesAndNewlines).prefix(180))
            if !text.isEmpty && seen.insert(text).inserted { labels.append(text) }
            if labels.count == 24 { break }
        }
        guard !labels.isEmpty else { throw BrowserToolError.actionFailed("当前页面没有读到可见文字，不能推测页面内容") }
        return "当前屏幕文字：" + String(labels.joined(separator: "，").prefix(900))
    }

    // MARK: routes

    /// Saved public tunnel URLs can disappear while the same Mac is still
    /// reachable locally. Authenticate on a LAN route only after its nonce
    /// proof succeeds, before sending any saved password or device token.
    /// `saved`: what is about to be sent comes from the Keychain.
    private func prepareAuthenticationRoute(saved: Bool) async throws {
        let found = await findRoute()
        try Task.checkCancellation()
        if found == nil, saved, mustProve {
            // A daemon that answers there with another key: the password
            // changed, or it is another Mac. Either way the person decides.
            if await Self.proves(publicBase, key: nil, session: probeSession) { throw DaemonError.sessionExpired }
            throw DaemonError.transport(.timedOut, "the Mac did not prove itself")
        }
        use(found)
    }

    /// A saved HTTP address can point to a different Mac after a network change.
    var mustProve: Bool {
        publicBase.scheme == "http" && lanKey != nil
    }

    /// The best route now: a LAN address that proves itself, else tailcat,
    /// else nil for the paired address as it is.
    func findRoute() async -> URL? {
        if let lan = await probeLAN() { return lan }
        guard let tailcat, await tailcat.known, !Task.isCancelled else { return nil }
        // Before the first pairing there is no key to check with. A code goes
        // to the address it names, if that one answers.
        if lanKey == nil, publicBase.scheme == "http",
           await Self.proves(publicBase, key: nil, session: probeSession) { return publicBase }
        return await tailcat.open(proof: lanKey)
    }

    /// Whether the daemon at `url` holds `key` (or, without one, answers like
    /// a daemon). Carries no credential.
    static func proves(_ url: URL, key: Data?, session: URLSession) async -> Bool {
        let nonce = Data((0..<24).map { _ in UInt8.random(in: 0...255) }).base64URL
        var components = URLComponents(url: url.appendingPathComponent("pair/probe"), resolvingAgainstBaseURL: false)
        components?.queryItems = [URLQueryItem(name: "n", value: nonce)]
        guard let probeURL = components?.url,
              let answer = try? await session.data(from: probeURL),
              (answer.1 as? HTTPURLResponse)?.statusCode == 200,
              let json = try? JSONSerialization.jsonObject(with: answer.0) as? [String: Any],
              let proof = json["proof"] as? String else { return false }
        guard let key else { return true }
        let expected = HMAC<SHA256>.authenticationCode(for: Data(nonce.utf8), using: SymmetricKey(data: key))
        return Data(expected).base64URL == proof
    }

    /// The first LAN address that proves, within the probe timeout, that it
    /// is the daemon this app paired with, or nil. The probe carries no
    /// credential: whoever else holds that IP on another network learns
    /// nothing, and is never sent the session.
    func probeLAN() async -> URL? {
        var candidates = lanCandidates.filter { $0 != publicBase }
        if publicBase.scheme == "http" { candidates.insert(publicBase, at: 0) }
        guard !candidates.isEmpty, let lanKey else { return nil }
        let session = probeSession
        return await withTaskGroup(of: URL?.self) { group in
            for url in candidates {
                group.addTask { await Self.proves(url, key: lanKey, session: session) ? url : nil }
            }
            for await hit in group {
                if let hit {
                    group.cancelAll()
                    return hit
                }
            }
            return nil
        }
    }

    /// Send requests to `url` (a probed LAN address) or, with nil, to the
    /// paired address. Returns whether the route changed.
    @discardableResult
    func use(_ url: URL?) -> Bool {
        let target = url ?? publicBase
        return routes.withLock { routes in
            routes.inDoubt = false
            guard routes.active != target else { return false }
            routes.active = target
            return true
        }
    }

    /// The Mac may no longer be at the LAN address in use: until it proves
    /// itself again, nothing with the session cookie goes there. Returns
    /// whether that applies; HTTPS and tunnel routes stay as they are.
    @discardableResult
    func doubtRoute() -> Bool {
        guard !onTunnel else { return false }
        return routes.withLock { routes in
            guard routes.lanKey != nil, routes.active.scheme == "http" else { return false }
            routes.inDoubt = true
            routes.doubts += 1
            return true
        }
    }

    var routeInDoubt: Bool { routes.withLock { $0.inDoubt } }

    /// Whether `request` may go out: a route in doubt has to prove itself first.
    private func settles(_ request: URLRequest) async -> Bool {
        let (aimed, key, doubts, inDoubt) = routes.withLock { ($0.active, $0.lanKey, $0.doubts, $0.inDoubt) }
        guard inDoubt else { return true }
        guard let key, request.url?.absoluteString.hasPrefix(aimed.absoluteString + "/") == true,
              await Self.proves(aimed, key: key, session: probeSession) else { return false }
        // Another network change while it answered makes this proof worthless.
        return routes.withLock { routes in
            guard routes.active == aimed, routes.doubts == doubts else { return false }
            routes.inDoubt = false
            return true
        }
    }

    /// `request` aimed at the paired address instead of `from`.
    private func onPublic(_ request: URLRequest, from: URL) -> URLRequest? {
        guard let url = request.url, url.absoluteString.hasPrefix(from.absoluteString) else { return nil }
        var moved = request
        moved.url = URL(string: publicBase.absoluteString + url.absoluteString.dropFirst(from.absoluteString.count))
        if moved.value(forHTTPHeaderField: "Origin") != nil {
            moved.setValue(publicBase.absoluteString.trimmingCharacters(in: CharacterSet(charactersIn: "/")),
                           forHTTPHeaderField: "Origin")
        }
        return moved.url == nil ? nil : moved
    }

    /// A request for `path` with the session cookie attached.
    func request(_ path: String) -> URLRequest {
        var request = URLRequest(url: base.appendingPathComponent( path))
        if let cookie { request.setValue(cookie, forHTTPHeaderField: "Cookie") }
        return request
    }

    func request(_ path: String, query: [URLQueryItem]) -> URLRequest {
        var request = request(path)
        if let url = request.url, var components = URLComponents(url: url, resolvingAgainstBaseURL: false) {
            components.queryItems = query
            request.url = components.url ?? url
        }
        return request
    }

    /// Send `request`. When it went to a LAN address and never got an
    /// answer, the client falls back to the paired address; a request that is
    /// safe to repeat (anything but a gesture, a mode change or `repeatable:
    /// false`) is retried there at once, a gesture is not, since it may have
    /// landed.
    func send(_ request: URLRequest, followRedirects: Bool = true,
              repeatable: Bool = true) async throws -> (Data, HTTPURLResponse) {
        var request = request
        if let cookie, request.value(forHTTPHeaderField: "Cookie") == nil {
            request.setValue(cookie, forHTTPHeaderField: "Cookie")
        }
        guard await settles(request) else {
            onLost?()
            throw DaemonError.unproven
        }
        do {
            return try await transmit(request, followRedirects: followRedirects)
        } catch let error as URLError where error.code != .cancelled {
            let lan = ([base] + lanCandidates).first {
                $0 != publicBase && request.url?.absoluteString.hasPrefix($0.absoluteString + "/") == true
            }
            guard let lan, lan != publicBase, !onTunnel, !mustProve else {
                doubtRoute()
                onLost?()
                throw Self.wrap(error)
            }
            if routes.withLock({ routes -> Bool in
                guard routes.active == lan else { return false }
                routes.active = publicBase
                routes.inDoubt = false
                return true
            }) {
                onFallback?()
            }
            guard repeatable, request.value(forHTTPHeaderField: "X-Phone-Owner") == nil,
                  let retry = onPublic(request, from: lan) else {
                throw Self.wrap(error)
            }
            do {
                return try await transmit(retry, followRedirects: followRedirects)
            } catch let error as DaemonError {
                throw error
            } catch let error as URLError {
                throw Self.wrap(error)
            } catch {
                throw DaemonError.unreachable(error.localizedDescription)
            }
        } catch let error as DaemonError {
            throw error
        } catch {
            throw DaemonError.unreachable(error.localizedDescription)
        }
    }

    /// A transport failure as a `DaemonError`. iOS reports a refused Local
    /// Network permission only inside the error's path description.
    static func wrap(_ error: URLError) -> DaemonError {
        if "\(error)".contains("Local network prohibited") { return .localNetworkDenied }
        return .transport(error.code, error.localizedDescription)
    }

    private func transmit(_ request: URLRequest, followRedirects: Bool) async throws -> (Data, HTTPURLResponse) {
        let delegate = followRedirects ? nil : NoRedirect()
        let (data, response) = try await session.data(for: request, delegate: delegate)
        guard let http = response as? HTTPURLResponse else {
            throw DaemonError.unreachable("not HTTP")
        }
        return (data, http)
    }
}

extension Data {
    /// base64url without padding, as the daemon writes it.
    init?(base64URL text: String) {
        var plain = text.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        plain += String(repeating: "=", count: (4 - plain.count % 4) % 4)
        self.init(base64Encoded: plain)
    }

    var base64URL: String {
        base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }
}

/// Keeps `/login`'s 303 visible so its Set-Cookie is read and the status checked.
final class NoRedirect: NSObject, URLSessionTaskDelegate {
    func urlSession(_ session: URLSession, task: URLSessionTask,
                    willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest) async -> URLRequest? {
        nil
    }
}
