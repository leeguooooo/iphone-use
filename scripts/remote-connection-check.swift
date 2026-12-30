import Foundation
import CryptoKit
import Security

private struct KeyState {
    var values: [String: Data] = [:]
    var deniedWrites: Set<String> = []
    var deniedReads: Set<String> = []
    var deleted: [String] = []
}
private let keys = LockedState(initialState: KeyState())
final class ConnectionDefaults: @unchecked Sendable {
    private let values = LockedState<[String: [String]]>(initialState: [:])
    func stringArray(forKey key: String) -> [String]? { values.withLock { $0[key] } }
    func set(_ value: [String], forKey key: String) { values.withLock { $0[key] = value } }
    func removeObject(forKey key: String) { values.withLock { _ = $0.removeValue(forKey: key) } }
}
let ConnectionCheckDefaults = ConnectionDefaults()
private func account(_ query: CFDictionary) -> String {
    (query as NSDictionary)[kSecAttrAccount as String] as! String
}
func FixtureSecItemCopyMatching(_ query: CFDictionary, _ result: UnsafeMutablePointer<CFTypeRef?>?) -> OSStatus {
    keys.withLock { state in
        let key = account(query)
        if state.deniedReads.contains(key) { return errSecInteractionNotAllowed }
        guard let value = state.values[key] else { return errSecItemNotFound }
        result?.pointee = value as NSData
        return errSecSuccess
    }
}
func FixtureSecItemUpdate(_ query: CFDictionary, _ attributes: CFDictionary) -> OSStatus {
    keys.withLock { state in
        let key = account(query)
        if state.deniedWrites.contains(key) { return errSecInteractionNotAllowed }
        guard state.values[key] != nil else { return errSecItemNotFound }
        state.values[key] = (attributes as NSDictionary)[kSecValueData as String] as? Data
        return errSecSuccess
    }
}
func FixtureSecItemAdd(_ query: CFDictionary, _ result: UnsafeMutablePointer<CFTypeRef?>?) -> OSStatus {
    keys.withLock { state in
        let key = account(query)
        if state.deniedWrites.contains(key) { return errSecInteractionNotAllowed }
        if state.values[key] != nil { return errSecDuplicateItem }
        state.values[key] = (query as NSDictionary)[kSecValueData as String] as? Data
        return errSecSuccess
    }
}
func FixtureSecItemDelete(_ query: CFDictionary) -> OSStatus {
    keys.withLock { state in
        let key = account(query)
        state.deleted.append(key);state.values.removeValue(forKey: key)
        return errSecSuccess
    }
}

private enum Reply: Sendable {
    case http(Int, String, [String: String] = [:])
    case failure(URLError.Code)
}

private final class FixtureProtocol: URLProtocol, @unchecked Sendable {
    static let handler = LockedState<(@Sendable (URLRequest) -> Reply)?>(initialState: nil)
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}
    override func startLoading() {
        guard let handler = Self.handler.withLock({ $0 }) else { fatalError("missing fixture") }
        switch handler(request) {
        case let .failure(code): client?.urlProtocol(self, didFailWithError: URLError(code))
        case let .http(code, text, headers):
            let response = HTTPURLResponse(url: request.url!, statusCode: code,
                                           httpVersion: "HTTP/1.1", headerFields: headers)!
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: Data(text.utf8))
            client?.urlProtocolDidFinishLoading(self)
        }
    }
}

/// A daemon at the end of the tunnel that answers every request with `body`.
private func serve(_ body: String) -> Int32 {
    let listener = socket(AF_INET, SOCK_STREAM, 0)
    var address = sockaddr_in()
    address.sin_family = sa_family_t(AF_INET)
    address.sin_addr.s_addr = inet_addr("127.0.0.1")
    var size = socklen_t(MemoryLayout<sockaddr_in>.size)
    withUnsafeMutablePointer(to: &address) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            precondition(bind(listener, $0, size) == 0 && listen(listener, 8) == 0)
            precondition(getsockname(listener, $0, &size) == 0)
        }
    }
    Thread.detachNewThread {
        while true {
            let peer = accept(listener, nil, nil)
            guard peer >= 0 else { return }
            var buffer = [UInt8](repeating: 0, count: 4096)
            let count = read(peer, &buffer, buffer.count)
            precondition(count > 0 && String(decoding: buffer[..<count], as: UTF8.self).hasPrefix("GET /pair/probe?"),
                         "only probes go through the tunnel here")
            let answer = "HTTP/1.1 200 OK\r\nContent-Length: \(body.utf8.count)\r\nConnection: close\r\n\r\n\(body)"
            _ = answer.withCString { write(peer, $0, strlen($0)) }
            close(peer)
        }
    }
    return Int32(UInt16(bigEndian: address.sin_port))
}

@main
private struct Checks {
    static let publicURL = URL(string: "https://expired-tunnel.example")!
    static let lanURL = URL(string: "http://192.0.2.4:44321")!
    static let proofKey = Data(repeating: 0x51, count: 32)
    static let cookie = ["Set-Cookie":"phone_session=synthetic-session; Path=/; Max-Age=28800"]

    static func client(key: Data? = proofKey) -> DaemonClient {
        let normal = URLSessionConfiguration.ephemeral
        normal.protocolClasses = [FixtureProtocol.self]
        let probe = URLSessionConfiguration.ephemeral
        probe.protocolClasses = [FixtureProtocol.self]
        return DaemonClient(base: publicURL, lanCandidates: [lanURL], lanKey: key,
                            configuration: normal, probeConfiguration: probe)
    }

    static func proof(_ request: URLRequest) -> Reply {
        precondition(request.httpMethod == "GET")
        precondition(request.value(forHTTPHeaderField: "Cookie") == nil)
        precondition(request.value(forHTTPHeaderField: "Authorization") == nil)
        precondition(request.httpBody == nil)
        let nonce = URLComponents(url: request.url!, resolvingAgainstBaseURL: false)!
            .queryItems!.first { $0.name == "n" }!.value!
        let signed = HMAC<SHA256>.authenticationCode(for: Data(nonce.utf8), using: SymmetricKey(data: proofKey))
        return .http(200, "{\"proof\":\"\(Data(signed).base64URL)\"}")
    }

    static func main() async throws {
        let events = LockedState<[String]>(initialState: [])
        FixtureProtocol.handler.withLock { handler in handler = { request in
            let url = request.url!
            events.withLock { $0.append("\(request.httpMethod!) \(url.host!)\(url.path)") }
            if url.host == lanURL.host, url.path == "/pair/probe" { return proof(request) }
            guard url.host == lanURL.host else { return .failure(.cannotFindHost) }
            if url.path == "/pair" { return .http(200, "{\"ok\":true}", cookie) }
            precondition(url.path == "/agent/status")
            precondition(request.value(forHTTPHeaderField: "Cookie") == "phone_session=synthetic-session")
            return .http(200, "{\"ok\":true,\"drivable\":true,\"device_state\":\"ready\"}")
        } }
        let saved = client()
        try await saved.renew(deviceToken: "synthetic-device-token")
        let status = try await saved.status()
        precondition(status.drivable && saved.onLAN)
        precondition(events.withLock { $0 } == ["GET 192.0.2.4/pair/probe", "POST 192.0.2.4/pair", "GET 192.0.2.4/agent/status"])
        print("PASS: saved pairing renews over verified LAN while its public URL is gone")

        events.withLock { $0 = [] }
        FixtureProtocol.handler.withLock { handler in handler = { request in
            events.withLock { $0.append("\(request.httpMethod!) \(request.url!.host!)\(request.url!.path)") }
            if request.url!.host == lanURL.host {
                precondition(request.url!.path == "/pair/probe")
                precondition(request.value(forHTTPHeaderField: "Cookie") == nil)
                precondition(request.httpBody == nil)
                return .http(200, "{\"proof\":\"invalid\"}")
            }
            return .failure(.cannotFindHost)
        } }
        do { try await client().renew(deviceToken: "synthetic-device-token"); fatalError("must fail") }
        catch { precondition(!events.withLock { $0.contains("POST 192.0.2.4/pair") }) }
        print("PASS: an unproven LAN endpoint never receives the saved credential")

        // A saved LAN address must prove itself even without a configured tunnel.
        for withTunnel in [false, true] {
            for answer in ["{\"proof\":\"invalid\"}", "<html>a router</html>"] {
                keys.withLock { $0 = KeyState() }
                let normal = URLSessionConfiguration.ephemeral, probe = URLSessionConfiguration.ephemeral
                normal.protocolClasses = [FixtureProtocol.self]
                probe.protocolClasses = [FixtureProtocol.self]
                let away = DaemonClient(base: lanURL, lanKey: proofKey, configuration: normal, probeConfiguration: probe)
                if withTunnel { await away.tailcat!.learn("tc" + String(repeating: "a", count: 40)) }
                FixtureProtocol.handler.withLock { handler in handler = { request in
                    precondition(request.url!.path == "/pair/probe" && request.httpBody == nil)
                    return .http(200, answer)
                } }
                do { try await away.renew(deviceToken: "synthetic-device-token"); fatalError("must fail") }
                catch DaemonError.sessionExpired { precondition(answer.contains("proof")) }
                catch DaemonError.transport(.timedOut, _) { precondition(answer.contains("router")) }
                do { try await away.login(password: "synthetic-password", saved: true); fatalError("must fail") } catch {}
            }
        }
        print("PASS: with or without a tunnel, a LAN address that proves nothing never receives a saved credential")

        do {
            keys.withLock { $0 = KeyState() }
            let normal = URLSessionConfiguration.ephemeral, probe = URLSessionConfiguration.ephemeral
            normal.protocolClasses = [FixtureProtocol.self]
            probe.protocolClasses = [FixtureProtocol.self]
            let rotated = DaemonClient(base: lanURL, lanKey: Data(repeating: 7, count: 32), configuration: normal, probeConfiguration: probe)
            FixtureProtocol.handler.withLock { handler in handler = { request in
                if request.url!.path == "/pair/probe" { return proof(request) }
                precondition(request.url!.path == "/login")
                precondition(request.value(forHTTPHeaderField: "X-IPhone-Use-Refresh-LAN") == "1")
                var headers = cookie
                headers["X-IPhone-Use-LAN-Key"] = proofKey.base64URL
                return .http(200, "ok", headers)
            } }
            try await rotated.login(password: "new-password")
            precondition(rotated.lanKey == proofKey)
            let rediscovered = await rotated.findRoute()
            precondition(rediscovered == lanURL)
            print("PASS: manual login refreshes the proof key after password rotation")
        }

        // Connected at the LAN address, then the phone changes networks.
        do {
            keys.withLock { $0 = KeyState() }
            let normal = URLSessionConfiguration.ephemeral, probe = URLSessionConfiguration.ephemeral
            normal.protocolClasses = [FixtureProtocol.self]
            probe.protocolClasses = [FixtureProtocol.self]
            let moving = DaemonClient(base: lanURL, lanKey: proofKey, configuration: normal, probeConfiguration: probe)
            await moving.tailcat!.learn("tc" + String(repeating: "a", count: 40))
            let home = LockedState<Bool>(initialState: true)
            let changesAgain = LockedState<Bool>(initialState: false)
            FixtureProtocol.handler.withLock { handler in handler = { request in
                if request.url!.path == "/pair/probe" {
                    if changesAgain.withLock({ let was = $0; $0 = false; return was }) { moving.doubtRoute() }
                    return home.withLock { $0 } ? proof(request) : .http(200, "{\"proof\":\"invalid\"}")
                }
                precondition(home.withLock { $0 }, "the session went to a computer that proved nothing")
                if request.url!.path == "/pair" { return .http(200, "{\"lan_key\":\"\(proofKey.base64URL)\"}", cookie) }
                return .http(200, "{\"ok\":true,\"drivable\":true,\"device_state\":\"ready\"}")
            } }
            try await moving.renew(deviceToken: "synthetic-device-token")
            _ = try await moving.status()
            home.withLock { $0 = false }
            precondition(moving.doubtRoute() && moving.routeInDoubt)
            do { _ = try await moving.status(); fatalError("must fail") } catch DaemonError.unproven {}
            guard case .notSent = await moving.deliver(.home) else { fatalError("a held gesture was not sent") }
            precondition(moving.routeInDoubt)
            home.withLock { $0 = true }
            // The network changes once more while the address is answering.
            changesAgain.withLock { $0 = true }
            do { _ = try await moving.status(); fatalError("must fail") } catch DaemonError.unproven {}
            precondition(moving.routeInDoubt)
            _ = try await moving.status()
            precondition(!moving.routeInDoubt)
        }
        print("PASS: after a network change the session waits until the LAN address proves itself again")

        // A code whose tunnel leads to another Mac, which also answers at the saved LAN address.
        do {
            keys.withLock { $0 = KeyState() }
            tunnelPort.withLock { $0 = serve("{\"proof\":\"another-mac\"}") }
            let normal = URLSessionConfiguration.ephemeral, probe = URLSessionConfiguration.ephemeral
            normal.protocolClasses = [FixtureProtocol.self]
            probe.protocolClasses = [FixtureProtocol.self]
            let other = DaemonClient(base: lanURL, lanKey: proofKey, configuration: normal, probeConfiguration: probe)
            await other.tailcat!.offer("tc" + String(repeating: "b", count: 40))
            FixtureProtocol.handler.withLock { handler in handler = { request in
                precondition(request.url!.path == "/pair/probe", "the code was spent on another Mac")
                return .http(200, "{\"proof\":\"another-mac\"}")
            } }
            do { _ = try await other.pair(code: "synthetic-code"); fatalError("must fail") } catch DaemonError.anotherMac {}
            tunnelPort.withLock { $0 = 0 }
            await other.tailcat!.offer(nil)
        }
        print("PASS: a code that leads to another Mac is refused before it is spent")

        FixtureProtocol.handler.withLock { handler in handler = { request in
            precondition(request.url!.host == publicURL.host, "a missing proof key must not use LAN")
            return .http(200, "{\"ok\":true}", cookie)
        } }
        let noProofKey = client(key: nil)
        try await noProofKey.renew(deviceToken: "synthetic-device-token")
        precondition(!noProofKey.onLAN)
        print("PASS: old profiles without a LAN proof key keep their original route")

        for body in ["<html>proxy login</html>", "{\"error\":\"unauthorized\"}"] {
            FixtureProtocol.handler.withLock { handler in handler = { _ in .http(401, body) } }
            do { try await client(key: nil).renew(deviceToken: "synthetic-device-token"); fatalError("must fail") }
            catch DaemonError.notIphoneUse {} // DeviceSession does not delete credentials for this error.
        }
        print("PASS: proxy or unrelated 401 responses are not classified as pairing revocation")

        FixtureProtocol.handler.withLock { handler in handler = { _ in .http(401, "{\"error\":\"device_token_invalid\"}") } }
        do { try await client(key: nil).renew(deviceToken: "synthetic-device-token"); fatalError("must fail") }
        catch DaemonError.pairingRevoked {}
        FixtureProtocol.handler.withLock { handler in handler = { _ in .http(401, "{\"error\":\"pairing_code_invalid\"}") } }
        do { _ = try await client(key: nil).pair(code: "synthetic-code"); fatalError("must fail") }
        catch DaemonError.pairingCodeInvalid {}
        print("PASS: genuine revocation and expired one-time codes still require reauthorization")

        keys.withLock { $0 = KeyState(values: ["old":Data("old-password".utf8)], deniedWrites:["old"]) }
        precondition(!Keychain.save(password: "new-password", for: "old"))
        precondition(Keychain.password(for: "old") == "old-password")
        precondition(keys.withLock { $0.deleted.isEmpty })
        print("PASS: a failed Keychain update keeps the original credential")

        let original = ["old":Data("password".utf8), "device:old":Data("device-token".utf8)]
        keys.withLock { $0 = KeyState(values: original, deniedWrites:["device:new"]) }
        ConnectionCheckDefaults.set(["http://192.0.2.4:44321"], forKey: "lanURLs:old")
        precondition(!CredentialMover.moveCredentials(from: "old", to: "new"))
        precondition(keys.withLock { $0.values["old"] == original["old"] && $0.values["device:old"] == original["device:old"] && $0.deleted.isEmpty })
        precondition(ConnectionCheckDefaults.stringArray(forKey: "lanURLs:old") != nil)
        keys.withLock { $0.deniedWrites = [] }
        precondition(CredentialMover.moveCredentials(from: "old", to: "new"))
        precondition(Keychain.password(for: "new") == "password")
        precondition(Keychain.password(for: "device:new") == "device-token")
        precondition(Keychain.password(for: "old") == nil)
        print("PASS: address migration deletes old credentials only after every copy succeeded")

        keys.withLock { $0 = KeyState(values: original, deniedReads:["old"]) }
        precondition(!CredentialMover.moveCredentials(from: "old", to: "new"))
        precondition(keys.withLock { $0.values == original && $0.deleted.isEmpty })
        precondition(ConnectProblem.noCredentials.resumesWhenCredentialsReturn)
        precondition(ConnectProblem.sessionExpired.resumesWhenCredentialsReturn)
        precondition(!ConnectProblem.pairingRevoked.resumesWhenCredentialsReturn)
        precondition(!ConnectProblem.wrongPassword.resumesWhenCredentialsReturn)
        print("PASS: unreadable credentials survive migration and can retry after unlock")
    }
}
