import CryptoKit
import XCTest
@testable import IPhoneUseRemote

/// Accounts (docs/design/accounts.md): the no-QR share key agreement, the
/// directory records, and signing in.
final class AccountTests: XCTestCase {
    private let relay = URL(string: "https://relay.example")!

    // MARK: share key agreement

    func testBothPhonesAgreeOnTheAccountShareSecret() throws {
        let record = ShareRecord.newAccountOffer(relay: relay, sharerName: "A")
        XCTAssertTrue(record.secret.isEmpty)
        let offer = try XCTUnwrap(record.offerPublicKey)
        let viewer = try XCTUnwrap(ShareAccountKey.viewer(offerPublic: offer, tunnel: record.id))
        let sharer = try XCTUnwrap(ShareAccountKey.sharer(offerKey: try XCTUnwrap(record.offerKey),
                                                          viewerPublic: viewer.publicKey, tunnel: record.id))
        XCTAssertEqual(viewer.secret, sharer)
        XCTAssertEqual(sharer.count, 32)
        // Bound to the tunnel: the same keys for another tunnel give another secret.
        let other = try XCTUnwrap(ShareAccountKey.sharer(offerKey: record.offerKey!, viewerPublic: viewer.publicKey, tunnel: "x" + record.id))
        XCTAssertNotEqual(other, sharer)
        // A swapped offer key (a lying directory) gives a different secret, so the check codes differ.
        let impostor = ShareRecord.newAccountOffer(relay: relay, sharerName: "A")
        let fooled = try XCTUnwrap(ShareAccountKey.viewer(offerPublic: impostor.offerPublicKey!, tunnel: record.id))
        XCTAssertNotEqual(ShareKeys(secret: fooled.secret).matchCode(viewer: "v"), ShareKeys(secret: sharer).matchCode(viewer: "v"))
        XCTAssertNil(ShareAccountKey.viewer(offerPublic: "not-a-key", tunnel: record.id))
    }

    func testAccountShareLocksToTheFirstViewerKey() throws {
        let record = ShareRecord.newAccountOffer(relay: relay, sharerName: "A")
        let changed = expectation(description: "locked")
        changed.assertForOverFulfill = false
        var events = ShareHost.Events()
        events.changed = { _ in changed.fulfill() }
        let host = ShareHost(record: record, role: .app, persist: false, events: events)

        // Nothing verifies against the empty secret, signed or not.
        let empty = ShareKeys(secret: Data())
        XCTAssertEqual(send(host, keys: empty, epk: nil, "GET", "/share/state").0, 401)

        let viewer = try XCTUnwrap(ShareAccountKey.viewer(offerPublic: record.offerPublicKey!, tunnel: record.id))
        let keys = ShareKeys(secret: viewer.secret)
        let (status, state) = send(host, keys: keys, epk: viewer.publicKey, "POST", "/share/join", body: ["name": "B"])
        XCTAssertEqual(status, 200)
        XCTAssertEqual(state["state"] as? String, "pending")
        wait(for: [changed], timeout: 1)
        XCTAssertEqual(host.current.secret, viewer.secret)
        XCTAssertNil(host.current.offerKey)

        // A second key arriving later cannot take over.
        let late = try XCTUnwrap(ShareAccountKey.viewer(offerPublic: record.offerPublicKey!, tunnel: record.id))
        XCTAssertEqual(send(host, keys: ShareKeys(secret: late.secret), epk: late.publicKey, "GET", "/share/state", viewer: "viewer-b").0, 401)
        XCTAssertEqual(host.current.secret, viewer.secret)
        // The first viewer carries on with or without the header.
        XCTAssertEqual(send(host, keys: keys, epk: nil, "GET", "/share/state").1["state"] as? String, "pending")
    }

    func testAccountRecordSurvivesTheKeychainRoundTrip() throws {
        let record = ShareRecord.newAccountOffer(relay: relay, sharerName: "A")
        let decoded = try JSONDecoder().decode(ShareRecord.self, from: JSONEncoder().encode(record))
        XCTAssertEqual(decoded, record)
        // Records written before accounts existed still decode.
        var old = try JSONSerialization.jsonObject(with: JSONEncoder().encode(ShareRecord.new(relay: relay, sharerName: "B"))) as! [String: Any]
        old.removeValue(forKey: "offerKey")
        old.removeValue(forKey: "viaAccount")
        let legacy = try JSONDecoder().decode(ShareRecord.self, from: JSONSerialization.data(withJSONObject: old))
        XCTAssertNil(legacy.viaAccount)
    }

    @discardableResult
    private func send(_ host: ShareHost, keys: ShareKeys, epk: String?, _ method: String, _ path: String,
                      viewer: String = "viewer-a", body: [String: Any]? = nil) -> (Int, [String: Any]) {
        var headers = keys.signedHeaders(method: method, path: path, viewer: viewer)
        if let epk { headers["x-share-epk"] = epk }
        let sealed = body.map { ShareKeys.seal(try! JSONSerialization.data(withJSONObject: $0), keys.control) } ?? Data()
        let sink = FrameRecorder()
        let id = UInt32.random(in: 1...UInt32.max)
        host.handle(RelayRequest(id: id, method: method, path: path, headers: headers, body: sealed), RelayResponder(id: id, tunnel: sink))
        let opened = ShareKeys.open(sink.body(id), keys.control)
            .flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
        return (sink.status(id) ?? 0, opened)
    }

    // MARK: directory

    func testServerConfigComesFromTheRelay() throws {
        let body = """
        {"version":1,"accounts":{"issuer":"https://id.example","app_client_id":"app","cli_client_id":"cli",
         "scopes":"openid profile email","authorization_endpoint":"https://id.example/authorize",
         "token_endpoint":"https://id.example/token","revocation_endpoint":null,
         "account_url":"https://id.example","account_delete_url":"https://id.example/api/account"}}
        """
        let server = try XCTUnwrap(AccountServer.parse(Data(body.utf8), relay: relay))
        XCTAssertEqual(server.clientID, "app")
        for endpoint in ["http://id.example/token", "https://user@id.example/token", "/token"] {
            let unsafe = body.replacingOccurrences(of: "https://id.example/token", with: endpoint)
            XCTAssertNil(AccountServer.parse(Data(unsafe.utf8), relay: relay))
        }
        XCTAssertNil(AccountServer.parse(Data(body.utf8), relay: URL(string: "http://relay.example")!))
        XCTAssertNil(server.revocationEndpoint)
        XCTAssertEqual(server.deleteURL?.absoluteString, "https://id.example/api/account")
        XCTAssertNil(AccountServer.parse(Data(#"{"version":1,"accounts":null}"#.utf8), relay: relay))
    }

    func testDirectoryListDecodesAndOrdersDaemonAddresses() throws {
        let now = Date().timeIntervalSince1970
        let body = """
        {"devices":[
          {"id":"mac-0123456789abcdefghij","kind":"mac","name":"Studio","updated_at":\(now),"created_at":1,
           "urls":{"lan":["http://192.168.0.5:44321"],"relay":"https://relay.example/p/abc","public":"https://me.example"}},
          {"id":"phone-0123456789abcdefgh","kind":"iphone","name":"Air","updated_at":\(now),"created_at":1,
           "share":{"relay":"https://relay.example","tunnel":"t","epk":"e","expires_at":\(now + 60)}},
          {"id":"phone-old-0123456789abcd","kind":"iphone","name":"Old","updated_at":1,"created_at":1,
           "share":{"relay":"https://relay.example","tunnel":"t","epk":"e","expires_at":\(now - 1)}}
        ]}
        """
        let list = try XCTUnwrap(AccountDevice.decodeList(Data(body.utf8)))
        XCTAssertEqual(list.map(\.name), ["Studio", "Air", "Old"])
        XCTAssertTrue(list[0].isDaemon)
        XCTAssertEqual(list[0].daemonAddresses.map(\.absoluteString),
                       ["https://me.example", "https://relay.example/p/abc", "http://192.168.0.5:44321"])
        // The account token never goes to the plain-HTTP LAN address.
        XCTAssertEqual(list[0].accountPairAddresses.map(\.absoluteString), ["https://me.example", "https://relay.example/p/abc"])
        var lanOnly = list[0]
        lanOnly.urls = .init(lan: ["http://192.168.0.5:44321"])
        XCTAssertTrue(lanOnly.accountPairAddresses.isEmpty)
        XCTAssertNotNil(list[1].openOffer())
        XCTAssertNil(list[2].openOffer())
    }

    // MARK: signing in

    func testAuthorizeURLAndCallback() throws {
        let server = AccountServer(relay: relay, issuer: "https://id.example", clientID: "app", scopes: "openid profile email",
                                   authorizationEndpoint: URL(string: "https://id.example/authorize")!,
                                   tokenEndpoint: URL(string: "https://id.example/token")!)
        let verifier = AccountPKCE.verifier()
        let url = try XCTUnwrap(AccountPKCE.authorizeURL(server, state: "s1", verifier: verifier))
        let items = Dictionary(uniqueKeysWithValues: (URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems ?? []).map { ($0.name, $0.value ?? "") })
        XCTAssertEqual(items["client_id"], "app")
        XCTAssertEqual(items["redirect_uri"], "iphoneuse://oauth/callback")
        XCTAssertEqual(items["code_challenge_method"], "S256")
        XCTAssertEqual(items["code_challenge"], Data(SHA256.hash(data: Data(verifier.utf8))).shareBase64URL)

        XCTAssertEqual(try AccountPKCE.code(from: URL(string: "iphoneuse://oauth/callback?code=c1&state=s1")!, state: "s1"), "c1")
        XCTAssertThrowsError(try AccountPKCE.code(from: URL(string: "iphoneuse://oauth/callback?code=c1&state=other")!, state: "s1"))
        XCTAssertThrowsError(try AccountPKCE.code(from: URL(string: "iphoneuse://oauth/callback?error=access_denied&state=s1")!, state: "s1"))
    }

    func testSessionRefreshesBeforeItRunsOut() {
        let server = AccountServer(relay: relay, issuer: "i", clientID: "c", scopes: "openid",
                                   authorizationEndpoint: relay, tokenEndpoint: relay)
        var session = AccountSession(server: server, accessToken: "a", accessExpiry: Date().addingTimeInterval(300),
                                     refreshToken: "r", sub: "u")
        XCTAssertFalse(session.needsRefresh())
        session.accessExpiry = Date().addingTimeInterval(30)
        XCTAssertTrue(session.needsRefresh())
    }

    func testClaimsDecodeFromAToken() {
        let payload = Data(#"{"sub":"u1","name":"Leo"}"#.utf8).shareBase64URL
        XCTAssertEqual(JWTClaims.decode("h." + payload + ".s")?["sub"] as? String, "u1")
        XCTAssertNil(JWTClaims.decode("garbage"))
    }
}
