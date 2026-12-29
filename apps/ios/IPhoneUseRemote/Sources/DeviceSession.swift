import Foundation
import Network
import Combine
import Security
import UIKit

/// One paired daemon (one phone): its session, the phone's status, the live
/// video stream and the gestures sent to it. `AppModel` holds one per saved
/// device.
@MainActor
final class DeviceSession: ObservableObject, Identifiable {
    typealias Phase = ConnectionInputs.Phase

    /// Who is showing this phone's video. The focused screen asks for the
    /// person's chosen quality; a tile always streams in performance mode
    /// (half size, low bit rate), which keeps several decoders cheap.
    enum ViewerRole { case tile, full }

    /// How stills stand in for the stream on a route that buffers it: how
    /// often one is fetched and how large. The full screen refreshes
    /// briskly; a grid tile only needs a small picture every couple of
    /// seconds (each poll is one request through the tunnel, and a grid
    /// polls once per tile).
    struct StillsPace: Equatable {
        let intervalMs: Int
        let maxSide: Int
    }

    nonisolated static func stillsPace(for role: ViewerRole) -> StillsPace {
        switch role {
        case .full: return StillsPace(intervalMs: 300, maxSide: 800)
        case .tile: return StillsPace(intervalMs: 2000, maxSide: 360)
        }
    }

    @Published var record: DeviceRecord
    nonisolated let id: UUID
    var address: String { record.address }
    /// The person's name for it, else the phone's own name and model.
    var name: String { record.displayName }
    /// The Mac's address (after the phone's name when the person renamed it).
    var secondaryName: String { record.secondaryText }
    /// The phone named itself differently from what the record remembers;
    /// `AppModel` saves it.
    @Published var onIdentity: ((UUID, PhoneIdentity) -> Void)?

    @Published var phase: Phase = .idle {
        didSet {
            if phase == .connecting, oldValue != .connecting { connectingSince = Date() }
            if phase != .connecting { connectingSince = nil }
        }
    }
    @Published var status: PhoneStatus? {
        didSet {
            trackStarting()
            if let device = status?.device, device != record.phone {
                record.phone = device
                onIdentity?(id, device)
            }
        }
    }
    /// When the current connection attempt started.
    @Published private(set) var connectingSince: Date?
    /// Status reads have failed since then while connected: the Mac went to
    /// sleep, the network changed, the tunnel dropped. Polling continues and
    /// clears it on the first answer.
    @Published private(set) var linkDownSince: Date?
    @Published private(set) var linkProblem: ConnectProblem?
    @Published private var pollFailures = 0
    /// When the daemon was first seen starting the device service.
    @Published private(set) var startingSince: Date?
    /// When the picture was first wanted and missing.
    @Published private(set) var videoWaitSince: Date?
    /// The next automatic connection attempt, while one is scheduled.
    @Published private(set) var nextRetryAt: Date?
    @Published private var retryAttempt = 0
    /// Bumped by every connection attempt; an attempt that finds it changed
    /// when it finishes was overtaken (a typed password, a disconnect) and
    /// leaves the session alone.
    @Published private var generation = 0
    /// Why the last attempt failed; cleared once connected.
    @Published private(set) var lastProblem: ConnectProblem?
    @Published private var retryTask: Task<Void, Never>?
    /// A scanned code that could not be traded yet (the Mac was unreachable).
    /// Codes live 5 minutes on the daemon, so it is tried until then, across
    /// an app relaunch too (kept in the Keychain next to the device token).
    var pendingPair: PendingPair? {
        get {
            guard let text = Keychain.password(for: Self.pairAccount(address)) else { return nil }
            let parts = text.split(separator: "|", maxSplits: 1).map(String.init)
            guard parts.count == 2, let at = TimeInterval(parts[0]) else { return nil }
            return PendingPair(code: parts[1], scannedAt: Date(timeIntervalSince1970: at))
        }
        set {
            if let newValue {
                Keychain.save(password: "\(newValue.scannedAt.timeIntervalSince1970)|\(newValue.code)",
                              for: Self.pairAccount(address))
            } else {
                Keychain.delete(for: Self.pairAccount(address))
            }
        }
    }

    private static func pairAccount(_ address: String) -> String { "pair:" + address }

    struct PendingPair: Equatable {
        let code: String
        let scannedAt: Date
        var fresh: Bool { Date().timeIntervalSince(scannedAt) < 290 }
    }
    @Published var videoLive = false
    @Published var videoMessage: String?
    @Published var toast: String?
    @Published var busy = false
    /// Set on every frame, so not observed: a view that read it would
    /// redraw 30–60 times a second. Read it under a timeline instead.
    var lastFrameAt: Date?
    /// Frames shown in the last second, updated once a second while the
    /// full screen shows this phone.
    @Published private(set) var fps = 0
    /// Round trip of a status read to the Mac (smoothed), in milliseconds.
    @Published private(set) var rttMs: Int?
    /// How long the last stream took from opening to its first frame.
    @Published private(set) var firstFrameMs: Int?
    private var framesThisSecond = 0
    private var streamOpenedAt: Date?
    @Published private var metricsTask: Task<Void, Never>?
    /// Wireframe shown over a picture the app blanked (see `captureRedacted`).
    @Published var redactedImage: UIImage?
    /// The picture from `/agent/mjpeg`, for a daemon with no H.264 encoder
    /// (the on-phone daemon answers `/agent/h264` with 501).
    @Published var mjpegImage: UIImage?
    private var mjpegReader: MJPEGStreamReader?
    private var h264Unavailable = false
    /// Requests go straight to the Mac on the LAN rather than through the
    /// paired (tunnel) address.
    @Published var onLAN = false
    /// Through tailcat, from any network.
    @Published private(set) var onTunnel = false
    /// The last gesture's result while sync is on, shown briefly on its tile.
    @Published var delivery: DeliveryNote?

    struct DeliveryNote: Equatable {
        let outcome: DeliveryOutcome
        let seq: Int
    }

    /// The paired address is a public https tunnel, so the route is worth
    /// showing: 局域网 when direct, 外网 when through the tunnel.
    var routeLabel: String? {
        guard let client, phase == .connected else { return nil }
        if onLAN { return String(localized: "局域网") }
        if onTunnel { return String(localized: "外网") }
        return client.publicBase.scheme == "https" ? String(localized: "外网") : nil
    }

    /// Auto over the relay (外网): the small, low-rate stream, so a weak
    /// cellular link shows a live picture instead of a stalled one. A daemon
    /// that predates `saver` reads it as performance.
    private var savesData: Bool {
        guard let client, videoPreference == .auto, !onLAN else { return false }
        return onTunnel || client.publicBase.scheme == "https"
    }

    /// The person's viewing choice for the focused screen. Tiles ignore it.
    @Published var videoPreference: VideoPreference = .auto {
        didSet { if videoPreference != oldValue { refreshQuality(fresh: true) } }
    }
    /// This iPhone reaches the network over cellular only.
    @Published var onCellular = false {
        didSet { if onCellular != oldValue { refreshQuality(fresh: false) } }
    }

    /// What the preference comes to right now (quality: native resolution,
    /// high frame rate). A change that alters the running stream reconnects
    /// it, starting on a fresh keyframe.
    @Published private(set) var preferQuality: Bool = false {
        didSet {
            guard preferQuality != oldValue else { return }
            guard reader != nil, streamQuality != wantedQuality else { return }
            restartStream()
        }
    }

    /// The route is local (the LAN, or an http address on it) as opposed to
    /// a public tunnel.
    var onLocalRoute: Bool {
        guard let client else { return false }
        if onLAN { return true }
        return !onTunnel && client.publicBase.scheme == "http"
    }

    private func refreshQuality(fresh: Bool) {
        // A fresh choice gets a fresh try at quality.
        if fresh { qualityUnavailable = false }
        preferQuality = videoPreference.wantsQuality(localRoute: onLocalRoute, cellular: onCellular)
    }

    /// Quality was asked for and no picture came (an older daemon that does
    /// not fall back on its own, on a phone whose encoder cannot do full
    /// size): this session streams performance until the choice changes.
    @Published private(set) var qualityUnavailable = false
    /// How long a quality stream may stay without a frame before that. The
    /// daemon falls back after 3 s itself, so this only catches older ones.
    static let qualityFirstFrameTimeout: TimeInterval = 8
    @Published private var qualityWatch: Task<Void, Never>?

    /// The app is in the background: hold no stream, so the daemon sees no
    /// viewer and its idle release works as if the app were closed.
    @Published var suspended = false {
        didSet {
            guard suspended != oldValue else { return }
            if suspended && !voiceCallKeepsConnection { cancelRetry() }
            updateStream()
            updateStatusPolling()
        }
    }

    /// A user-started voice call can reconnect its own loopback control
    /// connection in the background while video remains suspended.
    var voiceCallKeepsConnection = false {
        didSet {
            if !voiceCallKeepsConnection && suspended { cancelRetry() }
            if voiceCallKeepsConnection { Task { await retryIfWaiting() } }
            updateStatusPolling()
        }
    }

    /// Status is read only while someone can act on it: in the background
    /// (unless a voice call holds the connection) the poll pauses, and the
    /// foreground's first read is immediate.
    private func updateStatusPolling() {
        let wanted = client != nil && (!suspended || voiceCallKeepsConnection)
        if wanted, statusTask == nil {
            startPolling()
        } else if !wanted, let task = statusTask {
            task.cancel()
            statusTask = nil
        }
    }

    /// Opening a device is the request to drive it: an idle-released phone
    /// is started at once, once per foreground. `AppModel` allows it only
    /// for the device on screen (and sync members), never for every tile,
    /// so phones nobody looks at keep their idle release.
    @Published var autoWakeAllowed = false {
        didSet { if autoWakeAllowed && !oldValue { autoWakeTried = false } }
    }

    @Published private var redactedTask: Task<Void, Never>?
    /// Stills in place of the stream on a route that buffers it (see
    /// `DaemonClient.streamsBuffered`), paced for `stillsRole`.
    private var stillsTask: Task<Void, Never>?
    private var stillsRole: ViewerRole = .tile
    @Published private(set) var client: DaemonClient?
    @Published private var reader: H264StreamReader?
    /// The mode the running reader asked for.
    @Published private var streamQuality = false
    private weak var video: VideoDisplayView?
    @Published private var role: ViewerRole = .tile
    @Published private var statusTask: Task<Void, Never>?
    @Published private var reloginTask: Task<Bool, Never>?
    @Published private var autoWakeTried = false
    @Published private var deliverySeq = 0
    /// Network changes (Wi-Fi joined or left) re-check the LAN route.
    @Published private var pathMonitor: NWPathMonitor?
    @Published private var probeTask: Task<Void, Never>?
    @Published private var lastProbe: Date?
    /// While on the paired route, look for the LAN again this often.
    private static let reprobeInterval: TimeInterval = 30

    init(record: DeviceRecord) {
        self.record = record
        self.id = record.id
    }

    /// Saved credentials exist for this address: a paired device token or a
    /// password.
    static func hasCredentials(_ address: String) -> Bool {
        Keychain.password(for: deviceAccount(address)) != nil || Keychain.password(for: address) != nil
    }

    /// A scanned pairing's token for this address, if any.
    private var deviceToken: String? { Keychain.password(for: Self.deviceAccount(address)) }

    static func deviceAccount(_ address: String) -> String { "device:" + address }

    /// The daemon's LAN addresses last reported for `address` (`lan_urls`),
    /// kept for a password login, which does not report them.
    private static func savedLANCandidates(_ address: String) -> [URL] {
        (UserDefaults.standard.stringArray(forKey: lanURLsKey(address)) ?? [])
            .compactMap(DaemonClient.parse(address:))
    }

    private static func lanURLsKey(_ address: String) -> String { "lanURLs:" + address }

    /// Saves the client's LAN addresses and the key that checks them (a
    /// secret, so in the Keychain) for `address`.
    private static func saveLANRoutes(of client: DaemonClient, for address: String) {
        UserDefaults.standard.set(client.lanCandidates.map(\.absoluteString), forKey: lanURLsKey(address))
        if let key = client.lanKey {
            Keychain.save(password: key.base64URL, for: lanKeyAccount(address))
        }
    }

    private static func lanKeyAccount(_ address: String) -> String { "lan:" + address }

    /// The device moved to a new address (the person edited it): carry its
    /// password, pairing and LAN routes over, so nothing has to be re-entered.
    @discardableResult
    static func moveCredentials(from old: String, to new: String) -> Bool {
        guard old != new else { return true }
        let accounts: [(String) -> String] = [{ $0 }, deviceAccount, lanKeyAccount, pairAccount,
                                              TailcatRoute.addressAccount, TailcatRoute.keyAccount]
        TailcatRoute.drop(old)
        TailcatRoute.drop(new)
        var saved: [(String, String, String)] = []
        for account in accounts {
            switch Keychain.read(for: account(old)) {
            case let .value(secret): saved.append((account(old), account(new), secret))
            case .missing: break
            case .unavailable: return false
            }
        }
        // A locked/unavailable Keychain must not turn an address edit into
        // a permanent loss of all original credentials.
        for (_, target, secret) in saved {
            guard Keychain.save(password: secret, for: target) else { return false }
        }
        for (source, _, _) in saved { Keychain.delete(for: source) }
        let defaults = UserDefaults.standard
        if let urls = defaults.stringArray(forKey: lanURLsKey(old)) {
            defaults.set(urls, forKey: lanURLsKey(new))
            defaults.removeObject(forKey: lanURLsKey(old))
        }
        return true
    }

    static func savePassword(_ password: String, for address: String) {
        Keychain.save(password: password, for: address)
    }

    static func savedLANKey(_ address: String) -> Data? {
        Keychain.password(for: lanKeyAccount(address)).flatMap(Data.init(base64URL:))
    }

    /// Connect with a typed password, or (nil) with what was saved: the
    /// paired device token first, then the password.
    ///
    /// A failure the Mac may recover from on its own (asleep, unreachable,
    /// lockout) schedules the next attempt with backoff; one only the person
    /// can fix (wrong password, expired pairing) waits for them. The device
    /// stays saved either way.
    func connect(password typed: String?) async {
        // One attempt at a time; a typed password always gets its own.
        if typed == nil, phase == .connecting { return }
        cancelRetry()
        if typed != nil { lastProblem = nil }
        generation += 1
        let mine = generation
        guard let base = DaemonClient.parse(address: address) else {
            phase = .failed(.badAddress)
            return
        }
        let token = typed == nil ? deviceToken : nil
        let password = typed ?? Keychain.password(for: address)
        let code = typed == nil && token == nil ? pendingPair.flatMap { $0.fresh ? $0.code : nil } : nil
        guard token != nil || code != nil || password?.isEmpty == false else {
            pendingPair = nil
            phase = .failed(.noCredentials)
            return
        }
        phase = .connecting
        let client = DaemonClient(base: base, lanCandidates: Self.savedLANCandidates(address),
                                  lanKey: Self.savedLANKey(address))
        do {
            if let token {
                if let fresh = try await client.renew(deviceToken: token) {
                    Keychain.save(password: fresh, for: Self.deviceAccount(address))
                }
            } else if let code {
                let token = try await client.pair(code: code)
                Keychain.save(password: token, for: Self.deviceAccount(address))
                pendingPair = nil
            } else if let password {
                try await client.login(password: password, saved: typed == nil)
                guard mine == generation else { return }
                Keychain.save(password: password, for: address)
            }
            guard mine == generation else { return }
            try await adopt(client, generation: mine)
        } catch DaemonError.pairingRevoked where Keychain.password(for: address) != nil {
            guard mine == generation else { return }
            // The pairing died (password changed?); fall back to the password.
            Keychain.delete(for: Self.deviceAccount(address))
            phase = .idle
            await connect(password: nil)
        } catch {
            guard mine == generation else { return }
            fail(ConnectProblem(error))
        }
    }

    /// Record a failed attempt and decide what happens next.
    func fail(_ problem: ConnectProblem) {
        switch problem {
        case .pairingRevoked: Keychain.delete(for: Self.deviceAccount(address))
        case .pairCodeExpired: pendingPair = nil
        case .anotherMac:
            // The answer to a scan: a reconnect under way must not replace it.
            generation += 1
            cancelRetry()
        default: break
        }
        lastProblem = problem
        phase = .failed(problem)
        if problem.retryable { scheduleRetry(problem) }
    }

    /// Try again later, sooner at first. Paused while the app is in the
    /// background; coming back (or the network returning) retries at once.
    private func scheduleRetry(_ problem: ConnectProblem) {
        guard !suspended || voiceCallKeepsConnection else { return }
        let delay = RetryPolicy.delay(attempt: retryAttempt, problem: problem)
        retryAttempt += 1
        nextRetryAt = Date().addingTimeInterval(delay)
        retryTask = Task { [weak self] in
            try? await Task.sleep(for: .seconds(delay))
            guard !Task.isCancelled, let self else { return }
            self.retryTask = nil
            self.nextRetryAt = nil
            await self.connect(password: nil)
        }
    }

    private func cancelRetry() {
        retryTask?.cancel()
        retryTask = nil
        nextRetryAt = nil
    }

    /// Reconnect now if the device is waiting on something that may have
    /// changed (foreground, network back, pull to refresh). A device that
    /// needs a password is left alone.
    func retryIfWaiting() async {
        switch phase {
        case let .failed(problem) where !problem.needsLogin || pendingPair?.fresh == true
            || (problem.resumesWhenCredentialsReturn && Self.hasCredentials(address)):
            retryAttempt = 0
            await connect(password: nil)
        case .connected where linkDownSince != nil:
            await refreshStatus()
        default:
            break
        }
    }

    /// Commit a client that has a session (a login, a renewal or a fresh
    /// pairing). An existing connection is dropped only once the new one has
    /// answered a status read.
    func adopt(_ client: DaemonClient, generation expected: Int? = nil) async throws {
        // Authentication may already have selected a verified LAN route.
        // A dead public URL must not fail status before a LAN probe finishes.
        if !client.onLAN, !client.onTunnel, let lan = await client.probeLAN() { client.use(lan) }
        let status = try await client.status()
        if let expected, expected != generation { return }
        generation += 1
        if self.client != nil { teardown() }
        Self.saveLANRoutes(of: client, for: address)
        client.onFallback = { [weak self] in
            Task { @MainActor in self?.routeChanged() }
        }
        client.onLost = { [weak self] in
            Task { @MainActor in self?.reprobe() }
        }
        self.client = client
        self.status = status
        lastProbe = Date()
        onLAN = client.onLAN
        onTunnel = client.onTunnel
        refreshQuality(fresh: false)
        retryAttempt = 0
        lastProblem = nil
        cancelRetry()
        linkUp()
        phase = .connected
        // Not startPolling() directly: a connect that finishes in the
        // background (a voice call's reconnect excepted) stays paused.
        updateStatusPolling()
        startPathMonitor()
        updateStream()
    }

    // MARK: route

    /// Look for the LAN again (foreground, network change, periodically
    /// while on the tunnel) and switch routes if the answer changed.
    func reprobe() {
        guard let client, probeTask == nil, !client.lanCandidates.isEmpty || client.tailcat != nil else { return }
        probeTask = Task { [weak self] in
            let hit = await client.findRoute()
            guard let self, !Task.isCancelled else { return }
            self.probeTask = nil
            self.lastProbe = Date()
            guard self.client === client else { return }
            if hit == nil, client.mustProve {
                client.doubtRoute()
                return
            }
            if client.use(hit) { self.routeChanged() }
        }
    }

    /// The network changed or the stream dropped: a LAN address has to prove
    /// itself again before it gets anything, and there may be a better route.
    private func recheckRoute() {
        client?.doubtRoute()
        // A look begun before the change says nothing about the new network.
        probeTask?.cancel()
        probeTask = nil
        reprobe()
    }

    /// The route moved: requests already follow `client.base`; the stream
    /// holds its URL, so it reconnects on the new one.
    private func routeChanged() {
        guard let client else { return }
        onLAN = client.onLAN
        onTunnel = client.onTunnel
        let quality = preferQuality
        refreshQuality(fresh: false)
        // A quality change restarted the stream already.
        if reader != nil || mjpegReader != nil, quality == preferQuality { restartStream() }
    }

    private func startPathMonitor() {
        guard pathMonitor == nil else { return }
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { [weak self] path in
            guard path.status == .satisfied else { return }
            Task { @MainActor in self?.recheckRoute() }
        }
        monitor.start(queue: .main)
        pathMonitor = monitor
    }

    private func teardown() {
        metricsTask?.cancel()
        metricsTask = nil
        fps = 0
        rttMs = nil
        statusTask?.cancel()
        statusTask = nil
        probeTask?.cancel()
        probeTask = nil
        onLAN = false
        onTunnel = false
        redactedTask?.cancel()
        redactedTask = nil
        redactedImage = nil
        reader?.stop()
        reader = nil
        mjpegReader?.stop()
        mjpegReader = nil
        stillsTask?.cancel()
        stillsTask = nil
        mjpegImage = nil
        h264Unavailable = false
        client = nil
        status = nil
        videoLive = false
    }

    func disconnect() {
        generation += 1
        cancelRetry()
        teardown()
        pathMonitor?.cancel()
        pathMonitor = nil
        linkUp()
        lastProblem = nil
        phase = .idle
    }

    /// Drop every saved credential for this device.
    func forget() {
        pendingPair = nil
        Keychain.delete(for: address)
        Keychain.delete(for: Self.deviceAccount(address))
        Keychain.delete(for: Self.lanKeyAccount(address))
        TailcatRoute.forget(address)
        UserDefaults.standard.removeObject(forKey: Self.lanURLsKey(address))
        disconnect()
    }

    // MARK: video

    /// Show the stream in `video`. One view at a time: the newest attached
    /// one gets the frames (focusing a tile hands its stream to the full
    /// screen, or reconnects it when the quality differs).
    func attach(video: VideoDisplayView, role: ViewerRole) {
        let moved = self.video !== video
        self.video = video
        self.role = role
        if reader != nil, streamQuality != wantedQuality {
            restartStream()
            return
        }
        if moved, reader != nil {
            video.reset()
            requestKeyframe()
        }
        updateStream()
    }

    /// `video` is gone (tile scrolled away, screen closed). With no view left
    /// the stream stops: the daemon no longer counts this app as a viewer.
    func detach(video: VideoDisplayView) {
        guard self.video === video else { return }
        self.video = nil
        updateStream()
    }

    private var wantedQuality: Bool { role == .full && preferQuality && !qualityUnavailable }

    func requestKeyframe() {
        guard let client else { return }
        Task { await client.requestKeyframe() }
    }

    func frameArrived() {
        let now = Date()
        lastFrameAt = now
        framesThisSecond += 1
        if let opened = streamOpenedAt {
            streamOpenedAt = nil
            let ms = Int(now.timeIntervalSince(opened) * 1000)
            firstFrameMs = ms
            metricsLog.notice("first frame \(ms, privacy: .public) ms after the stream opened (\(self.streamQuality ? "quality" : "performance", privacy: .public))")
        }
        if !videoLive { videoLive = true }
        if videoWaitSince != nil { videoWaitSince = nil }
    }

    /// While the full screen shows this phone: count frames per second, and
    /// reopen a stream that went silent (the runner sends a frame at least
    /// every second, so silence means the connection died without saying so).
    private func updateMetrics() {
        let wanted = role == .full && video != nil && (reader != nil || mjpegReader != nil || stillsTask != nil)
        if wanted, metricsTask == nil {
            metricsTask = Task { [weak self] in
                var restarts = 0
                var lastRestart = Date.distantPast
                while !Task.isCancelled {
                    try? await Task.sleep(for: .seconds(1))
                    guard let self, !Task.isCancelled else { return }
                    let frames = self.framesThisSecond
                    self.framesThisSecond = 0
                    if self.fps != frames { self.fps = frames }
                    if frames > 0 {
                        restarts = 0
                    } else if let last = self.lastFrameAt, self.videoLive, restarts < 3,
                              Date().timeIntervalSince(last) > Self.stallRestartAfter,
                              Date().timeIntervalSince(lastRestart) > Self.stallRestartAfter {
                        restarts += 1
                        lastRestart = Date()
                        metricsLog.notice("stream silent for \(Int(Date().timeIntervalSince(last)), privacy: .public) s: reopening")
                        self.restartStream(keepPicture: true)
                    }
                }
            }
        } else if !wanted, let task = metricsTask {
            task.cancel()
            metricsTask = nil
            fps = 0
        }
    }

    /// A stream with no frame for this long is reopened.
    static let stallRestartAfter: TimeInterval = 6

    /// Reconnect the picture by hand (it never arrived).
    func reloadVideo() {
        videoWaitSince = Date()
        restartStream()
    }

    /// Stream only while someone shows the picture and the phone can show
    /// one; a parked phone has none.
    private func updateStream() {
        let showable = status.map {
            !$0.released && !$0.releasing && !$0.reconnecting
                && $0.deviceState != "offline" && $0.deviceState != "blocked"
        } ?? false
        let wanted = client != nil && video != nil && !suspended && showable && !Self.observeOnly
        if wanted, let client, client.streamsBuffered {
            reader?.stop()
            reader = nil
            mjpegReader?.stop()
            mjpegReader = nil
            // A tile promoted to the full screen (or the reverse) changes
            // pace: restart the poll, keeping the last picture up.
            if let task = stillsTask, stillsRole != role {
                task.cancel()
                stillsTask = nil
            }
            if stillsTask == nil {
                // Waiting for a picture only when there is none yet (a
                // restart for pace keeps the last still up).
                if videoWaitSince == nil, mjpegImage == nil { videoWaitSince = Date() }
                stillsRole = role
                let pace = Self.stillsPace(for: role)
                stillsTask = Task { [weak self] in
                    while !Task.isCancelled {
                        guard let self, let client = self.client, client.streamsBuffered else { return }
                        if let (data, _) = try? await client.screenshot(maxSide: pace.maxSide),
                           let image = UIImage(data: data), !Task.isCancelled {
                            self.mjpegImage = image
                            self.frameArrived()
                        }
                        try? await Task.sleep(for: .milliseconds(pace.intervalMs))
                    }
                }
            }
            updateMetrics()
            return
        } else if let task = stillsTask {
            task.cancel()
            stillsTask = nil
            mjpegImage = nil
            if !wanted { videoLive = false; videoWaitSince = nil }
        }
        if wanted, h264Unavailable, mjpegReader == nil, let client {
            let reader = MJPEGStreamReader(
                request: client.request("agent/mjpeg"),
                mayConnect: { !client.routeInDoubt },
                onImage: { [weak self] image in
                    self?.mjpegImage = image
                    self?.frameArrived()
                },
                onState: { [weak self] ok, why in
                    self?.videoMessage = why
                    if !ok { self?.videoLive = false }
                    if !ok, self?.client?.doubtRoute() == true { self?.reprobe() }
                    if why?.contains("401") == true {
                        Task { _ = await self?.relogin() }
                    }
                })
            mjpegReader = reader
            if videoWaitSince == nil { videoWaitSince = Date() }
            streamOpenedAt = Date()
            reader.start()
        } else if !wanted || !h264Unavailable, let reader = mjpegReader {
            reader.stop()
            mjpegReader = nil
            mjpegImage = nil
            if !wanted {
                videoLive = false
                videoWaitSince = nil
            }
        }
        if wanted, !h264Unavailable, reader == nil, let client {
            let quality = wantedQuality
            let reader = H264StreamReader(
                request: client.request(
                    "agent/h264",
                    query: [URLQueryItem(name: "mode", value: quality ? "quality" : (savesData ? "saver" : "performance"))]),
                mayConnect: { !client.routeInDoubt },
                onMessage: { [weak self] message in self?.video?.enqueue(message) },
                onState: { [weak self] ok, why in
                    if why?.contains("501") == true, let self {
                        // No H.264 here (the on-phone daemon): MJPEG instead.
                        self.h264Unavailable = true
                        self.restartStream()
                        return
                    }
                    self?.videoMessage = why
                    if !ok { self?.videoLive = false }
                    // A dropped stream on the LAN may mean the LAN is gone:
                    // check it, and fall back to the paired address if so.
                    if !ok, self?.client?.doubtRoute() == true { self?.reprobe() }
                    if why?.contains("401") == true {
                        Task { _ = await self?.relogin() }
                    }
                })
            self.reader = reader
            streamQuality = quality
            if videoWaitSince == nil { videoWaitSince = Date() }
            streamOpenedAt = Date()
            video?.reset()
            reader.start()
            qualityWatch?.cancel()
            if quality {
                let started = Date()
                qualityWatch = Task { [weak self, weak reader] in
                    try? await Task.sleep(for: .seconds(Self.qualityFirstFrameTimeout))
                    guard !Task.isCancelled, let self, let reader, self.reader === reader else { return }
                    if Self.qualityFailed(started: started, lastFrameAt: self.lastFrameAt) {
                        self.qualityUnavailable = true
                        self.restartStream()
                    }
                }
            }
        } else if !wanted, let reader {
            reader.stop()
            self.reader = nil
            videoLive = false
            videoWaitSince = nil
        }
        updateMetrics()
    }

    /// A quality stream that started at `started` has shown no frame since.
    nonisolated static func qualityFailed(started: Date, lastFrameAt: Date?) -> Bool {
        guard let lastFrameAt else { return true }
        return lastFrameAt < started
    }

    /// Reopen the stream. The last picture stays up meanwhile (the decoder
    /// is flushed without clearing it), so a reconnect does not flash.
    private func restartStream(keepPicture: Bool = false) {
        reader?.stop()
        reader = nil
        // The MJPEG fallback holds its URL too: reopen it on the current route.
        mjpegReader?.stop()
        mjpegReader = nil
        if !keepPicture { videoLive = false }
        updateStream()
    }

    /// The app came back to the foreground: allow one more automatic start,
    /// decided by the next fresh status read (the cached one may predate a
    /// hand-back made while the app was in the background).
    func becameActive() {
        autoWakeTried = false
        recheckRoute()
    }

    #if DEBUG
    /// `-observeOnly YES`: never wake the phone or open its video (UI checks
    /// against a daemon whose phone someone else is using).
    static let observeOnly = UserDefaults.standard.bool(forKey: "observeOnly")
    #else
    static let observeOnly = false
    #endif

    private func maybeAutoWake(_ status: PhoneStatus) {
        guard autoWakeAllowed, !Self.observeOnly, !autoWakeTried, !busy, status.released, !status.releasing,
              !status.humanHandoff, status.recoveryOwner.isEmpty || status.recoveryOwner == "daemon"
        else { return }
        autoWakeTried = true
        connectPhone()
    }

    /// While the app on screen hides it from capture, refresh the wireframe
    /// every 1.5 s; drop it as soon as the picture is real again. Only for
    /// the full screen: a tile shows the blank picture and its pill says why.
    private func updateRedactedOverlay() {
        let wanted = status?.captureRedacted == true && client != nil && role == .full && video != nil
        if wanted, redactedTask == nil {
            redactedTask = Task { [weak self] in
                while !Task.isCancelled {
                    guard let self, let client = self.client else { return }
                    if let (data, redacted) = try? await client.screenshot() {
                        self.redactedImage = redacted ? UIImage(data: data) : nil
                    }
                    try? await Task.sleep(for: .milliseconds(1500))
                }
            }
        } else if !wanted, let task = redactedTask {
            task.cancel()
            redactedTask = nil
            redactedImage = nil
        }
    }

    private func startPolling() {
        statusTask?.cancel()
        statusTask = Task { [weak self] in
            while !Task.isCancelled {
                guard let self, let client = self.client else { return }
                do {
                    let asked = Date()
                    let status = try await client.status()
                    guard self.client === client else { return }
                    self.noteRoundTrip(since: asked)
                    self.linkUp()
                    self.status = status
                    self.updateStream()
                    self.maybeAutoWake(status)
                    self.updateRedactedOverlay()
                    if !self.onLAN, Date().timeIntervalSince(self.lastProbe ?? .distantPast) > Self.reprobeInterval {
                        self.reprobe()
                    }
                } catch DaemonError.sessionExpired {
                    _ = await self.relogin()
                } catch {
                    guard self.client === client else { return }
                    self.linkFailed(ConnectProblem(error))
                }
                let pause: Double = self.linkDownSince != nil ? 3 : (self.status?.reconnecting == true ? 1 : 2)
                try? await Task.sleep(for: .seconds(pause))
            }
        }
    }

    /// Smooth the status read's round trip into `rttMs`.
    private func noteRoundTrip(since asked: Date) {
        let ms = Date().timeIntervalSince(asked) * 1000
        let smoothed = rttMs.map { Double($0) * 0.6 + ms * 0.4 } ?? ms
        let value = Int(smoothed.rounded())
        if value != rttMs { rttMs = value }
    }

    /// A status read failed. One miss is noise (a slow tunnel); two in a row
    /// mean the Mac is gone for now, which the screen says instead of
    /// showing a frozen picture as if it were live.
    private func linkFailed(_ problem: ConnectProblem) {
        pollFailures += 1
        linkProblem = problem
        // A 404 or an odd body from a session that worked is a hiccup (a
        // proxy, a restarting daemon), not proof the address is wrong.
        if problem.needsLogin {
            fail(problem)
            teardown()
            return
        }
        if pollFailures >= 2, linkDownSince == nil {
            linkDownSince = Date()
            reprobe()
        }
    }

    private func linkUp() {
        pollFailures = 0
        linkDownSince = nil
        linkProblem = nil
    }

    /// Note when the daemon started bringing the device service up, so the
    /// wait can be shown in seconds.
    private func trackStarting() {
        let starting = status.map { $0.reconnecting || $0.releasing } ?? false
        if starting, startingSince == nil { startingSince = Date() }
        if !starting { startingSince = nil }
    }

    /// The daemon's session cookie expires (8 h by default). Renew it with
    /// the paired device token, or log in again with the saved password;
    /// every caller shares one attempt.
    func relogin() async -> Bool {
        if let running = reloginTask { return await running.value }
        let task = Task { @MainActor [weak self] () -> Bool in
            guard let self, let client = self.client else { return false }
            let token = self.deviceToken
            let password = Keychain.password(for: self.address)
            guard token != nil || password != nil else {
                self.fail(.sessionExpired)
                self.teardown()
                return false
            }
            do {
                if let token {
                    do {
                        if let fresh = try await client.renew(deviceToken: token) {
                            Keychain.save(password: fresh, for: Self.deviceAccount(self.address))
                        }
                    } catch DaemonError.pairingRevoked where password != nil {
                        // The pairing died (password changed?); the saved password may still work.
                        Keychain.delete(for: Self.deviceAccount(self.address))
                        try await client.login(password: password!, saved: true)
                    }
                } else if let password {
                    try await client.login(password: password, saved: true)
                }
                Self.saveLANRoutes(of: client, for: self.address)
                // The stream still carries the old cookie: restart it.
                self.reader?.stop()
                self.reader = nil
                self.updateStream()
                return true
            } catch {
                let problem = ConnectProblem(error)
                // Not reaching the Mac is not a login problem: keep the
                // session and let polling show the link as down.
                guard problem.needsLogin || problem == .notIphoneUse else {
                    self.linkFailed(problem)
                    return false
                }
                self.fail(problem)
                self.teardown()
                return false
            }
        }
        reloginTask = task
        let ok = await task.value
        reloginTask = nil
        return ok
    }

    // MARK: control

    /// Drive this phone alone: one gesture, its result as a toast on failure.
    func send(_ action: PhoneAction) {
        Task { await perform(action) }
    }

    /// `send`, finishing once the daemon answered: typed text goes out one
    /// piece after the other, in order.
    func perform(_ action: PhoneAction) async {
        if let refusal = preflight() {
            Haptics.warning()
            if case .owned = refusal { show(refusal.sentence) } else { show(hintForUndrivable()) }
            return
        }
        guard let client else { return }
        let outcome = await client.deliver(action)
        await settle(outcome, announce: true)
    }

    /// Why a gesture cannot go to this phone right now, decided locally
    /// before anything is sent; nil when it can.
    func preflight() -> DeliveryOutcome? {
        guard client != nil, phase == .connected, let status else { return .notSent(reason: "not_connected") }
        // An agent's lease does not block a person's gesture (#522); a private
        // hold still answers 409 phone_owned from the daemon.
        if !status.drivable { return .notSent(reason: "not_drivable") }
        return nil
    }

    /// Follow up on a gesture's outcome. Nothing is replayed: an expired
    /// session is renewed for the next gesture; any other failure refreshes
    /// the status so the screen shows why.
    func settle(_ outcome: DeliveryOutcome, announce: Bool) async {
        switch outcome {
        case .ok:
            return
        case .notSent(reason: "unauthorized"):
            if await relogin(), announce { show(String(localized: "登录已刷新，请再操作一次")) }
        default:
            if announce { show(outcome.sentence) }
            await refreshStatus()
        }
    }

    /// Show a gesture's result on this device's tile for a moment.
    func note(_ outcome: DeliveryOutcome) {
        deliverySeq += 1
        let note = DeliveryNote(outcome: outcome, seq: deliverySeq)
        delivery = note
        Task {
            try? await Task.sleep(for: .seconds(outcome == .ok ? 1.5 : 4))
            if delivery == note { delivery = nil }
        }
    }

    func refreshStatus() async {
        guard let client else { return }
        do {
            let status = try await client.status()
            guard self.client === client else { return }
            linkUp()
            self.status = status
            updateStream()
        } catch DaemonError.sessionExpired {
            _ = await relogin()
        } catch {
            guard self.client === client else { return }
            linkFailed(ConnectProblem(error))
        }
    }

    /// Bring the device runner up so the phone can be driven again.
    func connectPhone() {
        setMode("agent", success: String(localized: "正在连接手机…手机锁着的话请解锁一次"))
    }

    /// Stop remote control and leave the phone to whoever holds it.
    func handBack() {
        setMode("human", success: String(localized: "已交还，远程控制已停止"))
    }

    private func setMode(_ mode: String, success: String) {
        guard let client, !busy else { return }
        busy = true
        Task {
            defer { busy = false }
            do {
                try await client.setMode(mode)
                show(success)
                await refreshStatus()
            } catch DaemonError.sessionExpired {
                if await relogin() { show(String(localized: "登录已刷新，请再点一次")) }
            } catch {
                show(ConnectProblem(error).title)
            }
        }
    }

    func show(_ message: String) {
        toast = message
        Task {
            try? await Task.sleep(for: .seconds(3))
            if toast == message { toast = nil }
        }
    }

    func hintForUndrivable() -> String {
        let p = presentation()
        return p.detail.isEmpty ? p.title : String(localized: "\(p.title)：\(p.detail)")
    }

    func inputs(now: Date = Date()) -> ConnectionInputs {
        ConnectionInputs(phase: phase, status: status, videoLive: videoLive || video == nil,
                         hasPicture: video?.hasPicture ?? false,
                         lastFrameAt: video == nil ? nil : lastFrameAt,
                         connectingSince: connectingSince, linkDownSince: linkDownSince,
                         linkProblem: linkProblem, startingSince: startingSince,
                         videoWaitSince: videoWaitSince, nextRetryAt: nextRetryAt,
                         lastProblem: lastProblem, waking: busy, now: now)
    }

    /// What every surface says about this device (see `ConnectionPresentation`).
    func presentation(now: Date = Date()) -> ConnectionPresentation {
        let input = inputs(now: now)
        var result = ConnectionPresentation.make(input)
        guard record.isThisPhone else { return result }
        switch input.phase {
        case .failed(.unreachable):
            result.title = String(localized: "本机执行服务未连接")
            result.short = result.title
            result.detail = String(localized: "请从 Mac 启动这台 iPhone 的执行服务，再重试连接。服务启动后，任务由手机自行执行。")
        case .connecting:
            result.title = String(localized: "正在连接本机执行服务…")
        case .connected where input.linkDownSince != nil:
            result.title = String(localized: "与本机执行服务的连接已断开")
            result.detail = String(localized: "正在自动重连…")
        default: break
        }
        return result
    }

    /// One short state for a pill or a tile.
    var shortState: String { presentation().short }

    var health: Health { presentation().tone }

    typealias Health = ConnectionPresentation.Tone
}

/// The control password lives in the Keychain, keyed by server address; a
/// paired device token under `device:<address>`.
enum Keychain {
    private static let service = "com.leeguoo.iphone-use.remote"

    fileprivate enum Read { case value(String), missing, unavailable }

    static func password(for account: String) -> String? {
        if case let .value(password) = read(for: account) { return password }
        return nil
    }

    fileprivate static func read(for account: String) -> Read {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var result: AnyObject?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        if status == errSecItemNotFound { return .missing }
        guard status == errSecSuccess, let data = result as? Data,
              let password = String(data: data, encoding: .utf8) else { return .unavailable }
        return .value(password)
    }

    @discardableResult
    static func save(password: String, for account: String) -> Bool {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        let attributes = [kSecValueData as String: Data(password.utf8)]
        let updated = SecItemUpdate(query as CFDictionary, attributes as CFDictionary)
        if updated == errSecSuccess { return true }
        guard updated == errSecItemNotFound else { return false }
        var item = query
        item[kSecValueData as String] = Data(password.utf8)
        item[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlock
        let added = SecItemAdd(item as CFDictionary, nil)
        if added == errSecDuplicateItem {
            return SecItemUpdate(query as CFDictionary, attributes as CFDictionary) == errSecSuccess
        }
        return added == errSecSuccess
    }

    static func delete(for account: String) {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        SecItemDelete(query as CFDictionary)
    }
}
