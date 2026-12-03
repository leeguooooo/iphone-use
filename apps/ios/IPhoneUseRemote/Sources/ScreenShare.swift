import Combine
import CryptoKit
import Foundation
import ReplayKit
import SwiftUI
import UIKit

// Phone-to-phone screen sharing with only this app installed (#452); the
// protocol is described in ScreenShareShared/ShareProtocol.swift.
//
// Limit, stated wherever this is offered: the viewer sees the screen and
// sends guidance (text, a point on the picture). It cannot tap, swipe or type
// on the sharing phone. For hands-on help across apps, FaceTime's own remote
// control is offered as the next step.

// MARK: - Sharing (this phone shows its screen)

@MainActor
final class ShareHostModel: ObservableObject {
    static let shared = ShareHostModel()

    enum Phase: Equatable {
        case idle
        /// Invite shown; nobody asked yet (or the last asker was refused).
        case waiting
        /// Someone asked; the person decides. (name, viewer id, check code)
        case asking(String, String, String)
        /// Approved; the person still has to start the system broadcast.
        case approved(String)
        case live(String)
        case ended(String)
    }

    @Published private(set) var record: ShareRecord?
    @Published private(set) var relayConnected = false
    @Published var relayAddress: String = UserDefaults.standard.string(forKey: "share.relay") ?? ShareConstants.defaultRelay.absoluteString

    private var host: ShareHost?
    private var tunnel: RelayTunnel?
    private var changedToken: ShareSignalToken?
    private var foreground: AnyCancellable?

    init() {
        changedToken = ShareSignal.observe(ShareConstants.changedNotification) {
            Task { @MainActor in ShareHostModel.shared.reload() }
        }
        foreground = NotificationCenter.default.publisher(for: UIApplication.willEnterForegroundNotification)
            .sink { _ in Task { @MainActor in ShareHostModel.shared.reconcile() } }
        // Only a share the extension is still running survives a relaunch: an
        // invite or approval from before had its tunnel die with the app.
        if let saved = ShareStore.load() {
            if saved.phase == .live { record = saved; reconcile() } else { ShareStore.clear() }
        }
    }

    /// A record still marked live while nothing captures the screen: the
    /// extension was killed (reinstall, crash) without saying so.
    func reconcile() {
        if var saved = ShareStore.load(), saved.phase == .live, !UIScreen.main.isCaptured {
            saved.phase = .ended
            saved.endedReason = String(localized: "共享已结束。")
            ShareStore.save(saved)
        }
        reload()
    }

    var phase: Phase {
        guard let record else { return .idle }
        switch record.phase {
        case .ended: return .ended(record.endedReason ?? String(localized: "共享已结束"))
        case .live: return .live(record.viewer?.name ?? "")
        case .waiting:
            if record.expired() { return .ended(String(localized: "邀请已过期，没有人加入。")) }
            guard let viewer = record.viewer else { return .waiting }
            return viewer.approved ? .approved(viewer.name) : .asking(viewer.name, viewer.id, record.keys.matchCode(viewer: viewer.id))
        }
    }

    var invite: ShareInvite? { record?.invite }

    /// A new invite (the old one, if any, stops working).
    /// `viaAccount`: offer it to the person's own signed-in devices (no QR
    /// code) through the account directory, on the account's relay.
    func begin(name: String, viaAccount: Bool = false) {
        endLocally(reason: nil, clear: true)
        var relay = AddressInput.relayURL(relayAddress) ?? ShareConstants.defaultRelay
        UserDefaults.standard.set(relay.absoluteString, forKey: "share.relay")
        if viaAccount, let accountRelay = AccountModel.shared.session?.server.relay { relay = accountRelay }
        let fresh = viaAccount ? ShareRecord.newAccountOffer(relay: relay, sharerName: name)
                               : ShareRecord.new(relay: relay, sharerName: name)
        guard ShareStore.save(fresh) else {
            record = nil
            return
        }
        record = fresh
        startTunnel(for: fresh)
        if viaAccount { Task { await AccountModel.shared.publishShareOffer(fresh) } }
        #if DEBUG
        // Device QA reads the invite without scanning (devicectl copy from Documents).
        if let documents = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first {
            try? fresh.invite.link.absoluteString.write(to: documents.appendingPathComponent("share-invite.txt"),
                                                        atomically: true, encoding: .utf8)
        }
        #endif
    }

    /// `viewer` is the id of the request the person was shown.
    func approve(viewer: String) {
        host?.approve(viewer: viewer)
        reload()
    }

    func deny(viewer: String) {
        host?.deny(viewer: viewer)
        reload()
    }

    /// Ends sharing from the app: the extension is told to stop (it tells the
    /// viewer), or, before the broadcast, the invite is retired.
    func stop() {
        if record?.phase == .live {
            ShareSignal.post(ShareConstants.stopNotification)
            // The extension marks the record ended and signals back; mark it
            // here too in case the extension is already gone.
            Task {
                try? await Task.sleep(nanoseconds: 1_500_000_000)
                if let saved = ShareStore.load(), saved.phase == .live {
                    var ended = saved
                    ended.phase = .ended
                    ended.endedReason = String(localized: "你已结束共享。")
                    ShareStore.save(ended)
                }
                reload()
            }
            return
        }
        endLocally(reason: String(localized: "你已结束共享。"), clear: false)
    }

    /// Forget a finished session.
    func reset() {
        endLocally(reason: nil, clear: true)
    }

    func reload() {
        guard let saved = ShareStore.load() else {
            if record?.phase == .live { record?.phase = .ended }
            return
        }
        guard saved.id == record?.id || record == nil else { return }
        record = saved
        // A viewer took the offer (its key fixed the secret), or the share
        // moved on: take it out of the directory.
        if saved.viaAccount == true, saved.offerKey == nil || saved.phase != .waiting {
            Task { await AccountModel.shared.clearShareOffer(for: saved.id) }
        }
        if saved.phase != .waiting {
            // The extension owns the tunnel now (or the session is over).
            tunnel?.stop()
            tunnel = nil
            host = nil
            relayConnected = false
        } else if tunnel == nil {
            startTunnel(for: saved)
        }
    }

    private func startTunnel(for record: ShareRecord) {
        var events = ShareHost.Events()
        events.changed = { _ in Task { @MainActor in ShareHostModel.shared.reload() } }
        let box = HostBox()
        events.hint = { hint, _ in
            box.host?.update { $0.addHint(hint) }
            Task { @MainActor in ShareHostModel.shared.reload() }
        }
        let host = ShareHost(record: record, role: .app, events: events)
        box.host = host
        let tunnel = RelayTunnel(relay: record.relay, id: record.id, key: record.tunnelKey, onState: { state in
            Task { @MainActor in ShareHostModel.shared.relayConnected = state == .open }
        }, handler: { request, responder in host.handle(request, responder) })
        self.host = host
        self.tunnel = tunnel
        tunnel.start()
    }

    private func endLocally(reason: String?, clear: Bool) {
        if let id = record?.id, record?.viaAccount == true {
            Task { await AccountModel.shared.clearShareOffer(for: id) }
        }
        tunnel?.stop()
        tunnel = nil
        host = nil
        relayConnected = false
        if clear {
            ShareStore.clear()
            record = nil
        } else if var current = record {
            current.phase = .ended
            current.endedReason = reason
            ShareStore.save(current)
            record = current
        }
    }
}

private final class HostBox: @unchecked Sendable {
    weak var host: ShareHost?
}

extension AddressInput {
    /// A relay origin typed by the person (`relay.example.com` or a full URL).
    static func relayURL(_ text: String) -> URL? {
        var t = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !t.isEmpty else { return nil }
        if !t.contains("://") { t = "https://" + t }
        guard var components = URLComponents(string: t), components.host?.isEmpty == false,
              components.scheme == "https" || components.scheme == "http" else { return nil }
        components.path = ""
        components.query = nil
        components.fragment = nil
        return components.url
    }
}

// MARK: - Viewing (this phone watches another)

@MainActor
final class ShareViewerModel: ObservableObject {
    enum Phase: Equatable {
        case joining
        case waitingApproval
        case waitingBroadcast
        case live
        /// Was live; the picture stopped and is being reopened.
        case reconnecting
        case finished(String)
    }

    let invite: ShareInvite
    let keys: ShareKeys
    @Published private(set) var phase: Phase = .joining
    @Published private(set) var lastFrame: Date?
    @Published private(set) var orientation: UInt32 = 0
    @Published var sending = false
    @Published var notice: String?
    weak var display: VideoDisplayView?

    /// Kept per invite, so a viewer that was closed or crashed rejoins as
    /// the viewer the sharer approved instead of a stranger.
    private let viewerID: String
    private let name: String
    /// Shown while waiting; the sharer sees the same four digits.
    var matchCode: String { keys.matchCode(viewer: viewerID) }
    private var loop: Task<Void, Never>?
    private var reader: ShareVideoReader?
    private var everLive = false
    private var offline = 0

    /// Account shares only: this viewer's ephemeral public key, sent on every
    /// request so the sharer can agree the same secret (docs/design/accounts.md).
    private let epk: String?

    init(invite: ShareInvite, name: String = UIDevice.current.name, epk: String? = nil) {
        self.invite = invite
        self.epk = epk
        keys = ShareKeys(secret: invite.secret)
        self.name = name
        let key = Self.viewerKey(invite.id)
        if let saved = UserDefaults.standard.string(forKey: key) {
            viewerID = saved
        } else {
            viewerID = shareRandomHex(16)
            UserDefaults.standard.set(viewerID, forKey: key)
        }
    }

    private static func viewerKey(_ inviteID: String) -> String { "share.viewer." + inviteID }

    var isOver: Bool { if case .finished = phase { return true } else { return false } }

    func start() {
        guard loop == nil, !isOver else { return }
        loop = Task { [weak self] in await self?.run() }
    }

    /// The viewer is done: tell the sharer, drop the picture and the keys.
    func leave() {
        let wasActive = !isOver
        finish(String(localized: "你已结束查看。"))
        guard wasActive else { return }
        Task { _ = try? await call("POST", "/share/leave") }
    }

    func sendText(_ text: String) async -> Bool {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return false }
        return await sendHint(["text": String(trimmed.prefix(500))],
                              confirmation: String(localized: "文字已发到对方的共享页"))
    }

    /// Normalized from the top-left of the upright picture.
    func sendPoint(x: Double, y: Double) async -> Bool {
        await sendHint(["x": min(1, max(0, x)), "y": min(1, max(0, y))],
                       confirmation: String(localized: "位置已发到对方的共享页"))
    }

    private func sendHint(_ body: [String: Any], confirmation: String) async -> Bool {
        guard !isOver else { return false }
        sending = true
        defer { sending = false }
        do {
            let (status, _) = try await call("POST", "/share/hint", body: body)
            guard !isOver else { return false }
            if status != 200 {
                notice = String(localized: "没发出去，对方可能已结束共享")
            } else {
                notice = confirmation
            }
            return status == 200
        } catch {
            guard !isOver else { return false }
            notice = String(localized: "没发出去：网络不通")
            return false
        }
    }

    // MARK: loop

    private func run() async {
        // Ask once; a viewer the person already approved (reconnect) is fine.
        do {
            let (status, state) = try await call("POST", "/share/join", body: ["name": name])
            if apply(state, status: status) { return }
        } catch ShareCallError.offline {
            finish(String(localized: "对方的手机现在没有在共享。请让对方打开 Phone Use Remote 的「共享屏幕」页面后再试。"))
            return
        } catch {
            // Network trouble: keep trying below.
        }
        while !Task.isCancelled, !isOver {
            if reader == nil {
                do {
                    let (status, state) = try await call("GET", "/share/state")
                    offline = 0
                    if apply(state, status: status) { return }
                } catch ShareCallError.offline {
                    offline += 1
                    // The sharer's tunnel is gone: after being live that means
                    // the share ended (a stop that could not tell us).
                    if offline >= 3 {
                        finish(everLive ? String(localized: "共享已结束。") : String(localized: "对方的手机已断开。"))
                        return
                    }
                } catch {
                    // Network trouble on this side: keep the picture, retry.
                }
            }
            try? await Task.sleep(nanoseconds: 1_500_000_000)
        }
    }

    /// Returns true when the session is over.
    func apply(_ state: [String: Any], status: Int) -> Bool {
        guard !isOver else { return true } // A reply may already be queued when the viewer leaves.
        switch state["state"] as? String ?? "" {
        case "pending": phase = .waitingApproval
        case "approved": phase = everLive ? .reconnecting : .waitingBroadcast
        case "live":
            if reader == nil { openVideo() }
        case "denied": finish(String(localized: "对方拒绝了这次查看。")); return true
        case "busy": finish(String(localized: "对方正在给另一台手机共享屏幕。")); return true
        case "expired": finish(String(localized: "邀请已过期，请让对方重新生成二维码。")); return true
        case "ended":
            finish((state["reason"] as? String).map { String(localized: "共享已结束：") + $0 } ?? String(localized: "共享已结束。"))
            return true
        case "none":
            // Our join did not register (another viewer was asking then).
            phase = .joining
            Task { _ = try? await call("POST", "/share/join", body: ["name": name]) }
        default:
            if status >= 400 { phase = .joining }
        }
        return false
    }

    private func openVideo() {
        let path = "/share/video"
        var request = URLRequest(url: invite.base.appendingPathComponent("share/video"))
        for (k, v) in keys.signedHeaders(method: "GET", path: path, viewer: viewerID) { request.setValue(v, forHTTPHeaderField: k) }
        if let epk { request.setValue(epk, forHTTPHeaderField: "x-share-epk") }
        let reader = ShareVideoReader(request: request, key: keys.video, onMessage: { [weak self] message in
            self?.received(message)
        }, onEnd: { [weak self] in
            self?.videoEnded()
        })
        self.reader = reader
        if !everLive { phase = .waitingBroadcast }
        reader.start()
    }

    func received(_ message: ShareVideoMessage) {
        guard !isOver else { return } // Stopping the reader cannot recall frames queued on the main actor.
        if message.isEnd {
            finish(String(localized: "对方已结束共享。"))
            return
        }
        if !everLive || phase != .live {
            everLive = true
            phase = .live
        }
        if message.orientation != orientation { orientation = message.orientation }
        lastFrame = Date()
        display?.enqueue(H264Message(keyframe: message.keyframe, ptsMicros: message.ptsMicros, annexB: message.annexB))
    }

    private func videoEnded() {
        reader = nil
        guard !isOver else { return }
        if everLive { phase = .reconnecting }
    }

    /// The decoder lost its place.
    func needKeyframe() {
        Task { _ = try? await call("POST", "/share/keyframe") }
    }

    private func finish(_ reason: String) {
        guard !isOver else { return }
        phase = .finished(reason)
        UserDefaults.standard.removeObject(forKey: Self.viewerKey(invite.id))
        loop?.cancel()
        reader?.stop()
        reader = nil
        display?.clearPicture()
        lastFrame = nil
        orientation = 0
        notice = nil
    }

    enum ShareCallError: Error { case offline, badResponse }

    /// One signed, sealed request; returns the status and the opened body.
    private func call(_ method: String, _ path: String, body: [String: Any]? = nil) async throws -> (Int, [String: Any]) {
        guard !isOver || path == "/share/leave" else { throw CancellationError() }
        var request = URLRequest(url: invite.base.appendingPathComponent(String(path.dropFirst())))
        request.httpMethod = method
        request.timeoutInterval = 20
        for (k, v) in keys.signedHeaders(method: method, path: path, viewer: viewerID) { request.setValue(v, forHTTPHeaderField: k) }
        if let epk { request.setValue(epk, forHTTPHeaderField: "x-share-epk") }
        if let body {
            let plain = try JSONSerialization.data(withJSONObject: body)
            request.httpBody = ShareKeys.seal(plain, keys.control)
            request.setValue("application/octet-stream", forHTTPHeaderField: "content-type")
        }
        let (data, response) = try await URLSession.shared.data(for: request)
        guard let http = response as? HTTPURLResponse else { throw ShareCallError.badResponse }
        if http.value(forHTTPHeaderField: "x-relay-error") == "phone_offline" { throw ShareCallError.offline }
        guard let plain = ShareKeys.open(data, keys.control),
              let object = try? JSONSerialization.jsonObject(with: plain) as? [String: Any] else {
            if http.statusCode == 502 || http.statusCode == 504 { throw ShareCallError.offline }
            throw ShareCallError.badResponse
        }
        return (http.statusCode, object)
    }
}

/// Reads `/share/video` and hands opened messages to the main actor.
final class ShareVideoReader: NSObject, URLSessionDataDelegate, @unchecked Sendable {
    private let request: URLRequest
    private let lock = NSLock()
    private var parser: ShareVideoParser
    private var session: URLSession?
    private let onMessage: @MainActor (ShareVideoMessage) -> Void
    private let onEnd: @MainActor () -> Void
    private var ok = false

    init(request: URLRequest, key: SymmetricKey,
         onMessage: @escaping @MainActor (ShareVideoMessage) -> Void,
         onEnd: @escaping @MainActor () -> Void) {
        self.request = request
        parser = ShareVideoParser(key: key)
        self.onMessage = onMessage
        self.onEnd = onEnd
    }

    func start() {
        let configuration = URLSessionConfiguration.default
        // The sharer repeats its last frame every 2 s, so 10 s of silence is a dead stream.
        configuration.timeoutIntervalForRequest = 10
        configuration.requestCachePolicy = .reloadIgnoringLocalCacheData
        let session = URLSession(configuration: configuration, delegate: self, delegateQueue: nil)
        lock.withLock { self.session = session }
        session.dataTask(with: request).resume()
    }

    func stop() {
        lock.withLock { session }?.invalidateAndCancel()
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive response: URLResponse,
                    completionHandler: @escaping (URLSession.ResponseDisposition) -> Void) {
        let good = (response as? HTTPURLResponse)?.statusCode == 200
        lock.withLock { ok = good }
        completionHandler(good ? .allow : .cancel)
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        let messages = lock.withLock { parser.push(data) }
        guard !messages.isEmpty else { return }
        let deliver = onMessage
        Task { @MainActor in messages.forEach(deliver) }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        session.finishTasksAndInvalidate()
        let end = onEnd
        Task { @MainActor in end() }
    }
}

/// The system's screen-broadcast sheet, preset to this app's extension. Its
/// own button is tiny and fixed; `ShareBroadcastPicker.present()` presses it
/// from our own button.
struct ShareBroadcastPicker: UIViewRepresentable {
    final class Holder {
        weak var picker: RPSystemBroadcastPickerView?
        @MainActor func present() {
            guard let picker else { return }
            for case let button as UIButton in picker.subviews { button.sendActions(for: .touchUpInside) }
        }
    }

    let holder: Holder

    func makeUIView(context: Context) -> RPSystemBroadcastPickerView {
        let picker = RPSystemBroadcastPickerView(frame: CGRect(x: 0, y: 0, width: 44, height: 44))
        picker.preferredExtension = ShareConstants.broadcastExtensionID
        picker.showsMicrophoneButton = false
        picker.alpha = 0.011
        // Our own button stands for it, also for VoiceOver.
        picker.accessibilityElementsHidden = true
        holder.picker = picker
        return picker
    }

    func updateUIView(_ view: RPSystemBroadcastPickerView, context: Context) {}
}
