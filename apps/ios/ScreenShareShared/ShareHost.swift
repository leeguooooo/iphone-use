import Foundation

/// Answers the viewer's requests on the sharing phone. The app runs one
/// while it waits for a viewer and asks the person to approve; the broadcast
/// extension runs one while the screen is shared.
///
/// Routes (all under the relay's `/p/<id>`, all signed, bodies sealed):
///   POST /share/join      {name}        ask to watch; the person approves
///   GET  /share/state                   pending / approved / live / denied / ended / busy / expired
///   GET  /share/video                   the picture (extension only)
///   POST /share/keyframe                the viewer's decoder lost its place
///   POST /share/hint      {text?,x?,y?} guidance shown to the person
///   POST /share/leave                   the viewer is done
final class ShareHost: @unchecked Sendable {
    enum Role: Sendable { case app, broadcast }

    struct Events: Sendable {
        /// The record changed (a join request arrived, the viewer left).
        var changed: @Sendable (ShareRecord) -> Void = { _ in }
        /// Guidance arrived (the hint, the viewer's name).
        var hint: @Sendable (ShareHint, String) -> Void = { _, _ in }
        var videoOpened: @Sendable (RelayResponder) -> Void = { _ in }
        var keyframe: @Sendable () -> Void = {}
        var viewerLeft: @Sendable () -> Void = {}
    }

    /// How long an unanswered request keeps others out.
    static let askHold: TimeInterval = 120

    let role: Role
    /// Changes once, when an account share agrees its secret with the viewer.
    private var keys: ShareKeys
    private let events: Events
    private let lock = NSLock()
    private var record: ShareRecord
    private let persist: Bool
    /// Proofs already used, so a captured request cannot be replayed.
    private var seenProofs: [String: Date] = [:]

    init(record: ShareRecord, role: Role, persist: Bool = true, events: Events) {
        self.record = record
        self.role = role
        self.persist = persist
        self.events = events
        keys = record.keys
    }

    var current: ShareRecord { lock.withLock { record } }

    /// Replace the record (the app approved, or another process changed it).
    func update(_ change: (inout ShareRecord) -> Void) {
        let snapshot = lock.withLock { () -> ShareRecord in
            change(&record)
            return record
        }
        if persist { ShareStore.save(snapshot) }
    }

    func handle(_ request: RelayRequest, _ responder: RelayResponder) {
        guard request.path.hasPrefix("/share/") else {
            responder.respond(status: 404, headers: ["content-type": "text/plain"], body: Data("not found\n".utf8))
            return
        }
        if let epk = request.headers["x-share-epk"] { adoptAccountViewer(epk) }
        let (keys, keyed) = lock.withLock { (self.keys, !record.secret.isEmpty) }
        // An account share has no secret until a viewer's key arrives: nothing
        // verifies against the empty one.
        guard keyed, let viewer = keys.verify(method: request.method, path: request.path, headers: request.headers),
              let proof = request.headers["x-share-proof"], freshProof(proof) else {
            responder.respond(status: 401, headers: ["content-type": "text/plain"], body: Data("bad signature\n".utf8))
            return
        }
        var body: [String: Any] = [:]
        if !request.body.isEmpty {
            guard let plain = ShareKeys.open(request.body, keys.control),
                  let object = try? JSONSerialization.jsonObject(with: plain) as? [String: Any] else {
                responder.respond(status: 400, headers: ["content-type": "text/plain"], body: Data("bad body\n".utf8))
                return
            }
            body = object
        }
        switch (request.method, request.path) {
        case ("POST", "/share/join"): join(viewer, name: body["name"] as? String, responder)
        case ("GET", "/share/state"): reply(responder, 200, state(for: viewer))
        case ("GET", "/share/video"): video(viewer, responder)
        case ("POST", "/share/keyframe"):
            guard approved(viewer) else { return reply(responder, 403, state(for: viewer)) }
            events.keyframe()
            reply(responder, 200, ["ok": true])
        case ("POST", "/share/hint"):
            guard approved(viewer) else { return reply(responder, 403, state(for: viewer)) }
            let hint = ShareHint(text: (body["text"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
                                 x: body["x"] as? Double, y: body["y"] as? Double)
            guard hint.isValid else { return reply(responder, 400, ["error": "bad_hint"]) }
            events.hint(hint, current.viewer?.name ?? "")
            reply(responder, 200, ["ok": true])
        case ("POST", "/share/leave"): leave(viewer, responder)
        default:
            reply(responder, 404, ["error": "not_found"])
        }
    }

    /// The first viewer key fixes an account share's secret; later keys are
    /// ignored (their requests then fail to verify).
    private func adoptAccountViewer(_ epk: String) {
        let locked: ShareRecord? = lock.withLock {
            guard record.secret.isEmpty, let offer = record.offerKey,
                  let secret = ShareAccountKey.sharer(offerKey: offer, viewerPublic: epk, tunnel: record.id) else { return nil }
            record.secret = secret
            record.offerKey = nil
            keys = ShareKeys(secret: secret)
            return record
        }
        guard let locked else { return }
        if persist { ShareStore.save(locked) }
        events.changed(locked)
    }

    /// Approve exactly the viewer the person was shown.
    @discardableResult
    func approve(viewer id: String) -> Bool {
        var ok = false
        update {
            let now = Date()
            guard $0.viewer?.id == id, $0.phase == .waiting, !$0.expired(now: now) else { return }
            ok = true
            guard $0.viewer?.approved == false else { return }
            $0.viewer?.approved = true
            $0.viewer?.approvedAt = now
        }
        return ok
    }

    func deny(viewer id: String) {
        update {
            guard $0.viewer?.id == id else { return }
            $0.denied.append(id)
            $0.viewer = nil
        }
    }

    /// The state a viewer sees.
    func state(for viewer: String, now: Date = Date()) -> [String: Any] {
        let r = current
        var out: [String: Any] = ["sharer": r.sharerName]
        if r.phase == .ended {
            out["state"] = "ended"
            if let reason = r.endedReason { out["reason"] = reason }
        } else if r.denied.contains(viewer) {
            out["state"] = "denied"
        } else if r.expired(now: now) {
            out["state"] = "expired"
        } else if let v = r.viewer, v.id == viewer {
            out["state"] = v.approved ? (role == .broadcast && r.phase == .live ? "live" : "approved") : "pending"
        } else if r.viewer != nil || r.phase == .live {
            out["state"] = "busy"
        } else {
            out["state"] = "none"
        }
        return out
    }

    private func join(_ viewer: String, name: String?, _ responder: RelayResponder) {
        let cleanName = String((name ?? "").trimmingCharacters(in: .whitespacesAndNewlines).prefix(60))
        var changed = false
        var refusal: [String: Any]?
        let now = Date()
        lock.withLock {
            if record.phase == .ended || record.denied.contains(viewer) { return }
            if record.expired(now: now) { refusal = ["state": "expired"]; return }
            if let v = record.viewer, v.id == viewer { return } // asked already
            // Only the extension serves a live session; it never takes new viewers.
            if role == .broadcast || record.viewer?.approved == true {
                refusal = ["state": "busy"]
                return
            }
            // An unanswered request holds the session for two minutes, so the
            // name the person is looking at cannot change under their thumb.
            if let v = record.viewer, now.timeIntervalSince(v.requestedAt) < Self.askHold {
                refusal = ["state": "busy"]
                return
            }
            record.viewer = ShareRecord.Viewer(id: viewer, name: cleanName.isEmpty ? "iPhone" : cleanName,
                                               approved: false, requestedAt: now)
            changed = true
        }
        if let refusal { return reply(responder, 409, refusal) }
        if changed {
            let snapshot = current
            if persist { ShareStore.save(snapshot) }
            events.changed(snapshot)
        }
        reply(responder, 200, state(for: viewer))
    }

    private func video(_ viewer: String, _ responder: RelayResponder) {
        guard approved(viewer) else { return reply(responder, 403, state(for: viewer)) }
        guard role == .broadcast, current.phase == .live else { return reply(responder, 409, state(for: viewer)) }
        responder.start(status: 200, headers: ["content-type": "application/octet-stream", "cache-control": "no-store"])
        events.videoOpened(responder)
    }

    private func leave(_ viewer: String, _ responder: RelayResponder) {
        guard current.viewer?.id == viewer else { return reply(responder, 200, state(for: viewer)) }
        if role == .broadcast {
            reply(responder, 200, ["ok": true])
            events.viewerLeft()
            return
        }
        update { $0.viewer = nil }
        events.changed(current)
        reply(responder, 200, ["ok": true])
    }

    private func approved(_ viewer: String) -> Bool {
        let r = current
        return r.phase != .ended && r.viewer?.id == viewer && r.viewer?.approved == true
    }

    private func freshProof(_ proof: String) -> Bool {
        let now = Date()
        return lock.withLock {
            seenProofs = seenProofs.filter { now.timeIntervalSince($0.value) < ShareConstants.clockSkew * 2 }
            if seenProofs[proof] != nil { return false }
            seenProofs[proof] = now
            return true
        }
    }

    private func reply(_ responder: RelayResponder, _ status: Int, _ object: [String: Any]) {
        let plain = (try? JSONSerialization.data(withJSONObject: object)) ?? Data("{}".utf8)
        responder.respond(status: status, headers: ["content-type": "application/octet-stream", "cache-control": "no-store"],
                          body: ShareKeys.seal(plain, lock.withLock { keys.control }))
    }
}
