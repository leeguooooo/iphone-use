import CryptoKit
import XCTest
@testable import IPhoneUseRemote

final class ScreenShareTests: XCTestCase {
    private let relay = URL(string: "https://relay.example")!

    // MARK: invite

    func testInviteLinkRoundTrips() throws {
        let record = ShareRecord.new(relay: relay, sharerName: "小王的 iPhone")
        let parsed = try XCTUnwrap(ShareInvite.parse(record.invite.link.absoluteString))
        XCTAssertEqual(parsed, record.invite)
        XCTAssertEqual(parsed.base.absoluteString, "https://relay.example/p/\(record.id)")
    }

    func testInviteRejectsBadParts() {
        let good = ShareRecord.new(relay: relay, sharerName: "A").invite.link.absoluteString
        XCTAssertNil(ShareInvite.parse(good.replacingOccurrences(of: "iphoneuse://view", with: "iphoneuse://pair")))
        XCTAssertNil(ShareInvite.parse("iphoneuse://view?r=https://relay.example&i=XYZ&k=\(Data(count: 32).shareBase64URL)"))
        let shortKey = Data(count: 16).shareBase64URL
        XCTAssertNil(ShareInvite.parse("iphoneuse://view?r=https://relay.example&i=\(String(repeating: "a", count: 32))&k=\(shortKey)"))
        XCTAssertNil(ShareInvite.parse("iphoneuse://view?r=ftp://relay.example&i=\(String(repeating: "a", count: 32))&k=\(Data(count: 32).shareBase64URL)"))
        // A Mac pairing link is not an invite, and the other way round.
        XCTAssertNil(ShareInvite.parse("iphoneuse://pair?u=http%3A%2F%2F1.2.3.4%3A8787&c=abc"))
        XCTAssertNil(PairLink.parse(good))
    }

    func testRelayAddressInput() {
        XCTAssertEqual(AddressInput.relayURL("relay.example.com")?.absoluteString, "https://relay.example.com")
        XCTAssertEqual(AddressInput.relayURL(" https://relay.example.com/p/x?y ")?.absoluteString, "https://relay.example.com")
        XCTAssertNil(AddressInput.relayURL(""))
        XCTAssertNil(AddressInput.relayURL("ftp://x"))
    }

    // MARK: signing and sealing

    func testSignedRequestsVerifyOnlyAsSigned() {
        let keys = ShareKeys(secret: shareRandomBytes(32))
        let now = Date()
        let headers = keys.signedHeaders(method: "GET", path: "/share/state", viewer: "v1", now: now)
        XCTAssertEqual(keys.verify(method: "GET", path: "/share/state", headers: headers, now: now), "v1")
        XCTAssertNil(keys.verify(method: "POST", path: "/share/state", headers: headers, now: now))
        XCTAssertNil(keys.verify(method: "GET", path: "/share/video", headers: headers, now: now))
        XCTAssertNil(keys.verify(method: "GET", path: "/share/state", headers: headers, now: now.addingTimeInterval(600)))
        var other = headers
        other["x-share-viewer"] = "v2"
        XCTAssertNil(keys.verify(method: "GET", path: "/share/state", headers: other, now: now))
        var noNonce = headers
        noNonce["x-share-nonce"] = nil
        XCTAssertNil(keys.verify(method: "GET", path: "/share/state", headers: noNonce, now: now))
        // Another invite's keys do not verify.
        XCTAssertNil(ShareKeys(secret: shareRandomBytes(32)).verify(method: "GET", path: "/share/state", headers: headers, now: now))
        // Two requests in the same second are still distinct.
        XCTAssertNotEqual(headers["x-share-proof"],
                          keys.signedHeaders(method: "GET", path: "/share/state", viewer: "v1", now: now)["x-share-proof"])
    }

    func testVideoFramesSurviveChunkingAndRejectWrongKey() {
        let keys = ShareKeys(secret: shareRandomBytes(32))
        let messages = [
            ShareVideoMessage(flags: ShareVideoMessage.flags(keyframe: true, orientation: 6), ptsMicros: 1_234_567,
                              annexB: Data([0, 0, 0, 1, 0x67, 1, 2, 3])),
            ShareVideoMessage(flags: 0, ptsMicros: 2_000_000, annexB: Data(repeating: 7, count: 5000)),
            ShareVideoMessage(flags: ShareVideoMessage.ended, ptsMicros: 0, annexB: Data()),
        ]
        let stream = messages.map { $0.frame(keys.video) }.reduce(Data(), +)
        var parser = ShareVideoParser(key: keys.video)
        var out: [ShareVideoMessage] = []
        var offset = 0
        while offset < stream.count {
            let end = min(stream.count, offset + 333)
            out += parser.push(stream.subdata(in: offset..<end))
            offset = end
        }
        XCTAssertEqual(out, messages)
        XCTAssertTrue(out[0].keyframe)
        XCTAssertEqual(out[0].orientation, 6)
        XCTAssertTrue(out[2].isEnd)

        var wrong = ShareVideoParser(key: ShareKeys(secret: shareRandomBytes(32)).video)
        XCTAssertTrue(wrong.push(stream).isEmpty)
        XCTAssertEqual(wrong.rejected, 3)
    }

    // MARK: host

    private func host(_ record: ShareRecord, role: ShareHost.Role = .app, events: ShareHost.Events = .init()) -> ShareHost {
        ShareHost(record: record, role: role, persist: false, events: events)
    }

    /// Sends one signed request and returns (status, opened body).
    @discardableResult
    private func ask(_ host: ShareHost, _ record: ShareRecord, _ method: String, _ path: String,
                     viewer: String = "viewer-a", body: [String: Any]? = nil, sign: Bool = true,
                     sink: FrameRecorder = FrameRecorder()) -> (Int, [String: Any]) {
        let keys = record.keys
        let headers = sign ? keys.signedHeaders(method: method, path: path, viewer: viewer) : [:]
        let sealed = body.map { ShareKeys.seal(try! JSONSerialization.data(withJSONObject: $0), keys.control) } ?? Data()
        let id = UInt32.random(in: 1...UInt32.max)
        host.handle(RelayRequest(id: id, method: method, path: path, headers: headers, body: sealed),
                    RelayResponder(id: id, tunnel: sink))
        let status = sink.status(id) ?? 0
        let opened = ShareKeys.open(sink.body(id), keys.control)
            .flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String: Any] } ?? [:]
        return (status, opened)
    }

    func testUnsignedAndReplayedRequestsAreRefused() {
        let record = ShareRecord.new(relay: relay, sharerName: "A")
        let h = host(record)
        XCTAssertEqual(ask(h, record, "GET", "/share/state", sign: false).0, 401)

        let headers = record.keys.signedHeaders(method: "GET", path: "/share/state", viewer: "v")
        let sink = FrameRecorder()
        h.handle(RelayRequest(id: 1, method: "GET", path: "/share/state", headers: headers, body: Data()), RelayResponder(id: 1, tunnel: sink))
        h.handle(RelayRequest(id: 2, method: "GET", path: "/share/state", headers: headers, body: Data()), RelayResponder(id: 2, tunnel: sink))
        XCTAssertEqual(sink.status(1), 200)
        XCTAssertEqual(sink.status(2), 401)
    }

    func testJoinWaitsForTheExactViewerToBeApproved() {
        let record = ShareRecord.new(relay: relay, sharerName: "A")
        let changed = expectation(description: "asked")
        var events = ShareHost.Events()
        events.changed = { _ in changed.fulfill() }
        let h = host(record, events: events)

        let (status, state) = ask(h, record, "POST", "/share/join", body: ["name": "小李的 iPhone"])
        XCTAssertEqual(status, 200)
        XCTAssertEqual(state["state"] as? String, "pending")
        wait(for: [changed], timeout: 1)
        XCTAssertEqual(h.current.viewer?.name, "小李的 iPhone")

        // Someone else with the link cannot take the pending slot.
        let (otherStatus, other) = ask(h, record, "POST", "/share/join", viewer: "viewer-b", body: ["name": "B"])
        XCTAssertEqual(otherStatus, 409)
        XCTAssertEqual(other["state"] as? String, "busy")
        XCTAssertEqual(h.current.viewer?.id, "viewer-a")

        // Approving a viewer the person was not shown does nothing.
        XCTAssertFalse(h.approve(viewer: "viewer-b"))
        XCTAssertTrue(h.approve(viewer: "viewer-a"))
        XCTAssertEqual(ask(h, record, "GET", "/share/state").1["state"] as? String, "approved")
        XCTAssertEqual(ask(h, record, "GET", "/share/state", viewer: "viewer-b").1["state"] as? String, "busy")
        // The app does not serve the picture; only the broadcast extension does.
        XCTAssertEqual(ask(h, record, "GET", "/share/video").0, 409)
    }

    func testDeniedViewerStaysDenied() {
        let record = ShareRecord.new(relay: relay, sharerName: "A")
        let h = host(record)
        ask(h, record, "POST", "/share/join", body: ["name": "X"])
        h.deny(viewer: "viewer-a")
        XCTAssertEqual(ask(h, record, "POST", "/share/join", body: ["name": "X"]).1["state"] as? String, "denied")
        XCTAssertNil(h.current.viewer)
    }

    func testExpiredInviteTakesNobody() {
        var record = ShareRecord.new(relay: relay, sharerName: "A")
        record.createdAt = Date().addingTimeInterval(-ShareConstants.inviteLifetime - 5)
        let h = host(record)
        let (status, state) = ask(h, record, "POST", "/share/join", body: ["name": "X"])
        XCTAssertEqual(status, 409)
        XCTAssertEqual(state["state"] as? String, "expired")
    }

    func testBroadcastServesVideoAndHintsOnlyToTheApprovedViewer() {
        var record = ShareRecord.new(relay: relay, sharerName: "A")
        record.viewer = .init(id: "viewer-a", name: "B", approved: true, requestedAt: Date())
        record.phase = .live
        let opened = expectation(description: "video")
        let hinted = expectation(description: "hint")
        var events = ShareHost.Events()
        events.videoOpened = { _ in opened.fulfill() }
        events.hint = { hint, from in
            XCTAssertEqual(hint.text, "点右上角的设置")
            XCTAssertEqual(from, "B")
            hinted.fulfill()
        }
        let h = host(record, role: .broadcast, events: events)

        XCTAssertEqual(ask(h, record, "GET", "/share/state").1["state"] as? String, "live")
        let sink = FrameRecorder()
        ask(h, record, "GET", "/share/video", sink: sink)
        XCTAssertEqual(sink.statuses.values.first, 200)
        wait(for: [opened], timeout: 1)

        XCTAssertEqual(ask(h, record, "GET", "/share/video", viewer: "viewer-b").0, 403)
        XCTAssertEqual(ask(h, record, "POST", "/share/hint", viewer: "viewer-b", body: ["text": "x"]).0, 403)
        XCTAssertEqual(ask(h, record, "POST", "/share/hint", body: ["text": "   "]).0, 400)
        XCTAssertEqual(ask(h, record, "POST", "/share/hint", body: ["x": 2.0, "y": 0.5]).0, 400)
        XCTAssertEqual(ask(h, record, "POST", "/share/hint", body: ["text": "点右上角的设置"]).0, 200)
        wait(for: [hinted], timeout: 1)
        // The live session takes no new viewers.
        XCTAssertEqual(ask(h, record, "POST", "/share/join", viewer: "viewer-c", body: ["name": "C"]).0, 409)
    }

    func testApprovalGoesStaleAndMatchCodesAgree() {
        var record = ShareRecord.new(relay: relay, sharerName: "A")
        record.viewer = .init(id: "v", name: "B", approved: false, requestedAt: Date())
        XCTAssertFalse(record.approvalFresh())
        let h = ShareHost(record: record, role: .app, persist: false, events: .init())
        XCTAssertTrue(h.approve(viewer: "v"))
        XCTAssertTrue(h.current.approvalFresh())
        XCTAssertFalse(h.current.approvalFresh(now: Date().addingTimeInterval(ShareConstants.approvalLifetime + 1)))
        // The viewer's code and the sharer's code come from the same keys.
        let viewerSide = ShareKeys(secret: ShareInvite.parse(record.invite.link.absoluteString)!.secret)
        XCTAssertEqual(viewerSide.matchCode(viewer: "v"), record.keys.matchCode(viewer: "v"))
        XCTAssertEqual(record.keys.matchCode(viewer: "v").count, 4)
        XCTAssertNotEqual(record.keys.matchCode(viewer: "v"), ShareKeys(secret: shareRandomBytes(32)).matchCode(viewer: "v"))
    }

    func testGuidanceIsKeptInTheRecordNewestLast() {
        var record = ShareRecord.new(relay: relay, sharerName: "A")
        record.addHint(ShareHint(text: "点设置"))
        record.addHint(ShareHint(x: 0.5, y: 0.25))
        record.addHint(ShareHint(text: ""))
        XCTAssertEqual(record.hints, ["点设置", "📍 50%, 25%"])
        for i in 0..<30 { record.addHint(ShareHint(text: "\(i)")) }
        XCTAssertEqual(record.hints?.count, 20)
        XCTAssertEqual(record.hints?.last, "29")
    }

    func testSlowViewerDropsFramesInsteadOfQueueing() {
        let sink = FrameRecorder()
        let responder = RelayResponder(id: 9, tunnel: sink)
        responder.start(status: 200)
        let frame = Data(repeating: 1, count: 200 * 1024)
        XCTAssertTrue(responder.send(frame))
        XCTAssertTrue(responder.send(frame))
        XCTAssertFalse(responder.send(frame), "past the 512 KB window")
        responder.acked(400 * 1024)
        XCTAssertTrue(responder.send(frame))
        let cancelled = expectation(description: "cancel")
        responder.onCancel { cancelled.fulfill() }
        responder.cancel()
        wait(for: [cancelled], timeout: 1)
        XCTAssertFalse(responder.send(frame))
    }
}

/// Records what a responder would have sent on the tunnel.
final class FrameRecorder: RelayFrameSink, @unchecked Sendable {
    private let lock = NSLock()
    private(set) var statuses: [UInt32: Int] = [:]
    private var bodies: [UInt32: Data] = [:]

    func sendJSON(_ object: [String: Any]) {
        guard let id = (object["id"] as? NSNumber)?.uint32Value ?? (object["id"] as? UInt32) else { return }
        if object["t"] as? String == "res", let s = object["s"] as? Int { lock.withLock { statuses[id] = s } }
    }

    func sendBinary(id: UInt32, _ bytes: Data) { lock.withLock { bodies[id, default: Data()].append(bytes) } }
    func forget(_ id: UInt32) {}
    func status(_ id: UInt32) -> Int? { lock.withLock { statuses[id] } }
    func body(_ id: UInt32) -> Data { lock.withLock { bodies[id] ?? Data() } }
}
