import XCTest
@testable import IPhoneUseRemote

/// The no-QR share over a real relay and account directory. Skipped unless
/// the test run gets an access token for the relay's identity provider:
///   TEST_RUNNER_ACCOUNT_TOKEN=<token> [TEST_RUNNER_ACCOUNT_RELAY=https://…] xcodebuild test …
@MainActor
final class AccountLiveTests: XCTestCase {
    func testSharerAndViewerFindEachOtherThroughTheDirectory() async throws {
        let env = ProcessInfo.processInfo.environment
        guard let token = env["ACCOUNT_TOKEN"], !token.isEmpty else { throw XCTSkip("no ACCOUNT_TOKEN") }
        let relay = URL(string: env["ACCOUNT_RELAY"] ?? "https://iphone-use-relay.leeguoo.com")!
        let deviceID = "e2e_" + shareRandomHex(12)

        func api(_ method: String, _ path: String, _ body: [String: Any]? = nil) async throws -> (Int, Data) {
            var request = URLRequest(url: relay.appendingPathComponent(String(path.dropFirst())))
            request.httpMethod = method
            request.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
            if let body {
                request.httpBody = try JSONSerialization.data(withJSONObject: body)
                request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            }
            let (data, response) = try await URLSession.shared.data(for: request)
            return ((response as? HTTPURLResponse)?.statusCode ?? 0, data)
        }

        // Sharer: an account offer, its tunnel, and its directory entry.
        let record = ShareRecord.newAccountOffer(relay: relay, sharerName: "E2E sharer")
        let host = ShareHost(record: record, role: .app, persist: false, events: .init())
        let opened = expectation(description: "tunnel open")
        opened.assertForOverFulfill = false
        let tunnel = RelayTunnel(relay: relay, id: record.id, key: record.tunnelKey, onState: { state in
            if state == .open { opened.fulfill() }
        }, handler: { request, responder in host.handle(request, responder) })
        tunnel.start()
        defer { tunnel.stop() }
        await fulfillment(of: [opened], timeout: 20)
        let expires = Int(Date().addingTimeInterval(600).timeIntervalSince1970)
        let put = try await api("PUT", "/v1/devices/" + deviceID, [
            "kind": "iphone", "name": "E2E sharer",
            "share": ["relay": relay.absoluteString, "tunnel": record.id, "epk": try XCTUnwrap(record.offerPublicKey), "expires_at": expires],
        ])
        XCTAssertEqual(put.0, 200, String(decoding: put.1, as: UTF8.self))

        // Viewer: finds the offer in the list and joins with an agreed key.
        let (status, data) = try await api("GET", "/v1/devices")
        XCTAssertEqual(status, 200)
        let device = try XCTUnwrap(AccountDevice.decodeList(data)?.first { $0.id == deviceID })
        let offer = try XCTUnwrap(device.openOffer())
        let agreed = try XCTUnwrap(ShareAccountKey.viewer(offerPublic: offer.epk, tunnel: offer.tunnel))
        let invite = ShareInvite(relay: URL(string: offer.relay)!, id: offer.tunnel, secret: agreed.secret, sharerName: device.name)
        let viewer = ShareViewerModel(invite: invite, name: "E2E viewer", epk: agreed.publicKey)
        viewer.start()
        defer { viewer.leave() }

        var asked: ShareRecord.Viewer?
        for _ in 0..<60 where asked == nil {
            try await Task.sleep(nanoseconds: 250_000_000)
            asked = host.current.viewer
        }
        let request = try XCTUnwrap(asked, "the sharer never saw the request")
        XCTAssertEqual(request.name, "E2E viewer")
        XCTAssertEqual(host.current.secret, agreed.secret)
        // Both screens show the same four digits.
        XCTAssertEqual(host.current.keys.matchCode(viewer: request.id), viewer.matchCode)

        XCTAssertTrue(host.approve(viewer: request.id))
        for _ in 0..<60 where viewer.phase != .waitingBroadcast {
            try await Task.sleep(nanoseconds: 250_000_000)
        }
        XCTAssertEqual(viewer.phase, .waitingBroadcast)

        let removed = try await api("DELETE", "/v1/devices/" + deviceID)
        XCTAssertEqual(removed.0, 200)
    }
}
