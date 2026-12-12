import Foundation

/// One request the relay forwarded over the tunnel.
struct RelayRequest: Sendable {
    let id: UInt32
    let method: String
    /// Path without the query, e.g. `/share/state`.
    let path: String
    /// Header names lowercased.
    let headers: [String: String]
    let body: Data
}

/// Where a responder's frames go: the tunnel, or a recorder in tests.
protocol RelayFrameSink: AnyObject, Sendable {
    func sendJSON(_ object: [String: Any])
    func sendBinary(id: UInt32, _ bytes: Data)
    func forget(_ id: UInt32)
}

/// The answer to one relayed request: either `respond` once, or `start`,
/// any number of `send`, then `end`. Safe from any thread.
final class RelayResponder: @unchecked Sendable {
    let id: UInt32
    private weak var tunnel: RelayFrameSink?
    private let lock = NSLock()
    private var started = false
    private var finished = false
    private var unacked = 0
    private var cancelHandler: (@Sendable () -> Void)?

    init(id: UInt32, tunnel: RelayFrameSink) {
        self.id = id
        self.tunnel = tunnel
    }

    var isOpen: Bool { lock.withLock { !finished } }

    /// Called once when the viewer goes away, the relay cancels, or the
    /// tunnel drops. Runs at once if that already happened.
    func onCancel(_ handler: @escaping @Sendable () -> Void) {
        let runNow = lock.withLock { () -> Bool in
            if finished { return true }
            cancelHandler = handler
            return false
        }
        if runNow { handler() }
    }

    func respond(status: Int, headers: [String: String] = [:], body: Data = Data()) {
        start(status: status, headers: headers)
        if !body.isEmpty { _ = send(body, force: true) }
        end()
    }

    func start(status: Int, headers: [String: String] = [:]) {
        let first = lock.withLock { () -> Bool in
            guard !started, !finished else { return false }
            started = true
            return true
        }
        guard first else { return }
        let pairs = headers.map { [$0.key, $0.value] }
        tunnel?.sendJSON(["t": "res", "id": id, "s": status, "h": pairs])
    }

    /// Sends one chunk of the body. Returns false (and sends nothing) when
    /// more than the tunnel window is still unacknowledged, i.e. the viewer
    /// is slow: the caller drops the frame rather than queue it.
    @discardableResult
    func send(_ chunk: Data, force: Bool = false) -> Bool {
        let ok = lock.withLock { () -> Bool in
            guard started, !finished else { return false }
            // A chunk larger than the whole window still goes out when nothing is pending.
            if !force, unacked > 0, unacked + chunk.count > RelayTunnel.window { return false }
            unacked += chunk.count
            return true
        }
        guard ok, let tunnel else { return false }
        var offset = 0
        repeat {
            let part = chunk.subdata(in: offset..<min(chunk.count, offset + RelayTunnel.maxChunk))
            tunnel.sendBinary(id: id, part)
            offset += RelayTunnel.maxChunk
        } while offset < chunk.count
        return true
    }

    func end() {
        let wasOpen = lock.withLock { () -> Bool in
            guard !finished else { return false }
            finished = true
            cancelHandler = nil
            return true
        }
        if wasOpen { tunnel?.sendJSON(["t": "end", "id": id]); tunnel?.forget(id) }
    }

    func acked(_ bytes: Int) {
        lock.withLock { unacked = max(0, unacked - bytes) }
    }

    /// The relay or the tunnel is done with this request.
    func cancel() {
        let handler = lock.withLock { () -> (@Sendable () -> Void)? in
            guard !finished else { return nil }
            finished = true
            defer { cancelHandler = nil }
            return cancelHandler
        }
        handler?()
    }
}

/// The phone's side of the relay tunnel (`/t/<id>`), as described at the top
/// of `relay/src/index.ts`: requests arrive as JSON text frames, answers go
/// back as `res`, binary body chunks (4-byte id prefix) and `end`.
final class RelayTunnel: NSObject, URLSessionWebSocketDelegate, RelayFrameSink, @unchecked Sendable {
    /// Body bytes a request may have unacknowledged (same as the daemon).
    static let window = 512 * 1024
    /// Largest binary message; the relay's WebSocket limit is 1 MiB.
    static let maxChunk = 256 * 1024

    enum State: Equatable, Sendable { case connecting, open, closed(replaced: Bool) }

    private let url: URL
    private let key: String
    private let handler: @Sendable (RelayRequest, RelayResponder) -> Void
    private let onState: @Sendable (State) -> Void
    private let lock = NSLock()
    private var session: URLSession!
    private var task: URLSessionWebSocketTask?
    private var responders: [UInt32: RelayResponder] = [:]
    private var stopped = false
    private var attempt = 0
    private var pingTimer: DispatchSourceTimer?
    private let sendQueue = DispatchQueue(label: "relay-tunnel.send")
    private let workQueue = DispatchQueue(label: "relay-tunnel.work")

    /// `relay` is the relay's origin (`https://relay.example`); `id` and `key`
    /// come from the share record.
    init(relay: URL, id: String, key: String,
         onState: @escaping @Sendable (State) -> Void,
         handler: @escaping @Sendable (RelayRequest, RelayResponder) -> Void) {
        var components = URLComponents(url: relay.appendingPathComponent("t").appendingPathComponent(id),
                                       resolvingAgainstBaseURL: false)!
        components.scheme = relay.scheme == "http" ? "ws" : "wss"
        url = components.url!
        self.key = key
        self.handler = handler
        self.onState = onState
        super.init()
        let configuration = URLSessionConfiguration.default
        configuration.timeoutIntervalForRequest = 30
        configuration.waitsForConnectivity = false
        let queue = OperationQueue()
        queue.maxConcurrentOperationCount = 1
        queue.underlyingQueue = workQueue
        session = URLSession(configuration: configuration, delegate: self, delegateQueue: queue)
    }

    func start() {
        lock.withLock { stopped = false }
        connect()
    }

    /// Closes the tunnel and fails whatever is in flight. Does not reconnect.
    func stop() {
        let (task, open) = lock.withLock { () -> (URLSessionWebSocketTask?, [RelayResponder]) in
            stopped = true
            let t = self.task
            self.task = nil
            let open = Array(responders.values)
            responders.removeAll()
            pingTimer?.cancel()
            pingTimer = nil
            return (t, open)
        }
        open.forEach { $0.cancel() }
        task?.cancel(with: .normalClosure, reason: nil)
        session.invalidateAndCancel()
    }

    private func connect() {
        var request = URLRequest(url: url)
        request.setValue("Bearer \(key)", forHTTPHeaderField: "Authorization")
        let task = session.webSocketTask(with: request)
        task.maximumMessageSize = 2 << 20
        let go = lock.withLock { () -> Bool in
            guard !stopped else { return false }
            self.task = task
            return true
        }
        guard go else { return }
        onState(.connecting)
        task.resume()
        receive(on: task)
    }

    private func receive(on task: URLSessionWebSocketTask) {
        task.receive { [weak self] result in
            guard let self else { return }
            switch result {
            case .success(.string(let text)):
                self.handleText(text)
                self.receive(on: task)
            case .success(.data):
                self.receive(on: task) // the relay sends no binary
            case .success:
                self.receive(on: task)
            case .failure:
                self.dropped(task, replaced: task.closeCode.rawValue == 4000)
            }
        }
    }

    private func handleText(_ text: String) {
        guard let data = text.data(using: .utf8),
              let frame = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let kind = frame["t"] as? String, let rawID = frame["id"] as? NSNumber else { return }
        let id = rawID.uint32Value
        switch kind {
        case "req":
            let full = frame["p"] as? String ?? "/"
            let path = String(full.split(separator: "?", maxSplits: 1, omittingEmptySubsequences: false).first ?? "/")
            var headers: [String: String] = [:]
            for pair in frame["h"] as? [[String]] ?? [] where pair.count == 2 {
                headers[pair[0].lowercased()] = pair[1]
            }
            let body = (frame["b"] as? String).flatMap { Data(base64Encoded: $0) } ?? Data()
            let responder = RelayResponder(id: id, tunnel: self)
            lock.withLock { responders[id] = responder }
            handler(RelayRequest(id: id, method: (frame["m"] as? String ?? "GET").uppercased(), path: path,
                                 headers: headers, body: body), responder)
        case "ack":
            let n = (frame["n"] as? NSNumber)?.intValue ?? 0
            lock.withLock { responders[id] }?.acked(n)
        case "cancel":
            let responder = lock.withLock { responders.removeValue(forKey: id) }
            responder?.cancel()
            sendJSON(["t": "end", "id": id])
        default:
            break
        }
    }

    func forget(_ id: UInt32) {
        lock.withLock { _ = responders.removeValue(forKey: id) }
    }

    func sendJSON(_ object: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: object),
              let text = String(data: data, encoding: .utf8) else { return }
        send(.string(text))
    }

    func sendBinary(id: UInt32, _ bytes: Data) {
        var prefix = id.bigEndian
        var message = Data(bytes: &prefix, count: 4)
        message.append(bytes)
        send(.data(message))
    }

    private func send(_ message: URLSessionWebSocketTask.Message) {
        // One queue keeps a request's frames in order.
        sendQueue.async { [weak self] in
            guard let task = self?.lock.withLock({ self?.task }) else { return }
            task.send(message) { _ in }
        }
    }

    private func dropped(_ task: URLSessionWebSocketTask, replaced: Bool) {
        let (current, open, again) = lock.withLock { () -> (Bool, [RelayResponder], Bool) in
            guard self.task === task else { return (false, [], false) }
            self.task = nil
            pingTimer?.cancel()
            pingTimer = nil
            let open = Array(responders.values)
            responders.removeAll()
            return (true, open, !stopped && !replaced)
        }
        guard current else { return }
        open.forEach { $0.cancel() }
        onState(.closed(replaced: replaced))
        guard again else { return }
        let delay = lock.withLock { () -> Double in
            attempt += 1
            return min(30, pow(2, Double(min(attempt, 5) - 1)))
        }
        workQueue.asyncAfter(deadline: .now() + delay) { [weak self] in self?.connect() }
    }

    // MARK: URLSessionWebSocketDelegate

    func urlSession(_ session: URLSession, webSocketTask: URLSessionWebSocketTask,
                    didOpenWithProtocol protocol: String?) {
        let timer = DispatchSource.makeTimerSource(queue: workQueue)
        timer.schedule(deadline: .now() + 20, repeating: 20)
        // The relay answers "ping" itself, without waking its object.
        timer.setEventHandler { [weak self] in self?.send(.string("ping")) }
        lock.withLock {
            attempt = 0
            pingTimer?.cancel()
            pingTimer = timer
        }
        timer.resume()
        onState(.open)
    }

    func urlSession(_ session: URLSession, webSocketTask: URLSessionWebSocketTask,
                    didCloseWith closeCode: URLSessionWebSocketTask.CloseCode, reason: Data?) {
        dropped(webSocketTask, replaced: closeCode.rawValue == 4000)
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        guard let ws = task as? URLSessionWebSocketTask else { return }
        dropped(ws, replaced: ws.closeCode.rawValue == 4000)
    }
}
