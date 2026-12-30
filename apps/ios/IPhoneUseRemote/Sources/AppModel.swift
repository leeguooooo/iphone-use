import Foundation
import Network
import Combine

/// The app: the saved devices (one session each), which one is on screen,
/// sync mode, pairing, and the demo.
@MainActor
final class AppModel: ObservableObject {
    @Published private(set) var devices: [DeviceRecord] = []
    @Published private(set) var sessions: [UUID: DeviceSession] = [:]

    /// The device shown full screen; nil shows the overview grid.
    @Published var focusedID: UUID? {
        didSet {
            guard focusedID != oldValue else { return }
            updateAutoWake()
            DeviceStore.saveFocused(focusedID, to: defaults)
        }
    }

    /// Sync ("同步"): every gesture on the lead goes to the lead and each
    /// follower at once. Nil when off.
    @Published private(set) var sync: SyncGroup?

    struct SyncGroup: Equatable {
        var lead: UUID
        var followers: [UUID]
        var members: [UUID] { [lead] + followers.filter { $0 != lead } }
    }

    /// Adding a device (first launch, or from the device list).
    @Published var adding = false
    @Published var addError: String?
    @Published var toast: String?

    /// The device whose address and password are being edited (a login
    /// prompt, or Settings › Edit).
    @Published var editing: EditTarget?
    /// The scanner is open (from a device's "scan again" button).
    @Published var scanning = false

    struct EditTarget: Identifiable, Equatable {
        let id: UUID
    }

    /// This iPhone has a network path at all.
    @Published private(set) var online = true
    @Published private var pathMonitor: NWPathMonitor?

    /// What became of adding or editing a device.
    enum AddOutcome: Equatable {
        /// Connected; the device is on screen.
        case connected(UUID)
        /// Saved, but not connected right now; the device retries on its own.
        case saved(UUID, ConnectProblem)
        /// Not saved: the message says why. `canSaveAnyway` offers to keep
        /// it regardless (something answered, but not the way expected).
        case rejected(String, canSaveAnyway: Bool)
    }

    /// The recorded demo, while someone is trying the app without a Mac.
    @Published var demo: DemoSession?

    /// The person's viewing choice for the focused screen, remembered on this
    /// device. Tiles always stream in performance mode.
    @Published var videoPreference: VideoPreference = VideoPreference.load(from: .standard) {
        didSet {
            guard videoPreference != oldValue else { return }
            UserDefaults.standard.set(videoPreference.rawValue, forKey: VideoPreference.key)
            for session in sessions.values { session.videoPreference = videoPreference }
        }
    }
    /// This iPhone is on cellular only (auto video picks performance).
    @Published private(set) var onCellular = false

    /// A pairing link opened from outside the app (the camera's landing page,
    /// or any other app). It waits for the person to confirm, so a stray link
    /// cannot silently add a server.
    @Published var pendingLink: PairLink?
    /// A screen-share invite to watch (link, QR scan, paste).
    @Published var shareInvite: ShareInviteItem?

    /// The Agent screen (a goal typed here, carried out by a daemon).
    @Published var agentOpen = false
    @Published var assistantNavigationRequest: UUID?
    let agent: AgentController
    let voiceCall = AssistantVoiceCall()

    var thisPhoneSession: DeviceSession? {
        let local = devices.compactMap { sessions[$0.id] }.filter { $0.record.isThisPhone }
        return local.sorted { a, b in
            @MainActor func score(_ s: DeviceSession) -> Int {
                (s.phase == .connected ? 10 : 0) + (s.status?.drivable == true ? 20 : 0) + (s.record.address.contains(":18787") ? 1 : 0)
            }
            return score(a) > score(b)
        }.first
    }

    private static var localRuntimeQAEnabled: Bool {
        #if DEBUG
        ProcessInfo.processInfo.arguments.contains("--local-runtime-qa") || ProcessInfo.processInfo.arguments.contains("--voice-runtime-qa")
        #else
        false
        #endif
    }
    private let defaults: UserDefaults
    private var connectingStandalone = false

    /// Attach the phone's own authenticated service without asking for an
    /// address/password or creating a second companion-app workflow.
    func connectStandaloneControlIfReady() async -> Bool {
        guard DeviceStore.supportsStandaloneControl,
              !connectingStandalone else { return false }
        if let record = devices.first(where: { $0.address == DeviceStore.standalonePhoneAddress }),
           sessions[record.id]?.phase == .connected { return true }
        connectingStandalone = true
        defer { connectingStandalone = false }
        do {
            let token = try ProtectedStore.token("daemon_token")
            var request = URLRequest(url: URL(string: DeviceStore.standalonePhoneAddress + "/agent/status")!)
            request.timeoutInterval = 3
            request.setValue("Bearer " + token, forHTTPHeaderField: "Authorization")
            let (data, response) = try await URLSession.shared.data(for: request)
            guard (response as? HTTPURLResponse)?.statusCode == 200, data.count < 1_048_576,
                  let status = try JSONSerialization.jsonObject(with: data) as? [String: Any],
                  status["drivable"] as? Bool == true else { return false }
            let priorFocus = focusedID
            let chooseLocal = agent.target == nil || agent.target?.record.isThisPhone == true
            let outcome = await add(address: DeviceStore.standalonePhoneAddress,
                                    password: try ProtectedStore.token("daemon_password"))
            guard case let .connected(id) = outcome else { return false }
            if chooseLocal { agent.targetID = id }
            else { focusedID = priorFocus }
            return true
        } catch { return false }
    }

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        agent = AgentController(defaults: defaults)
        agent.app = self
        #if DEBUG
        // Device QA imports credentials privately, never as launch arguments
        // or source constants. Consume and remove the temporary file once.
        if ProcessInfo.processInfo.arguments.contains("--local-control-stop") { DeviceQAOptions.clear() }
        else { DeviceQAOptions.capture() }
        if ProcessInfo.processInfo.arguments.contains("--private-model-import") {
            let file = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
                .appendingPathComponent("private-model-import.json")
            defer { try? FileManager.default.removeItem(at: file) }
            do {
                let profile = try JSONDecoder().decode(PrivateModelProfile.self, from: Data(contentsOf: file))
                let provider = try profile.provider()
                ModelSettingsStore.setSecret(profile.key, for: provider.keyAccount)
                agent.settings.assist.insert(provider, at: 0)
                agent.settings.allowModelFallback = false
                agent.settings.sendModels = true
            } catch { toast = "私有模型配置导入失败，原有模型配置已保留。" }
        }
        // Screenshots: `-demo YES [-demoScreen <id>]` opens the demo directly.
        if defaults.bool(forKey: "demo") {
            demo = DemoSession(startingAt: defaults.string(forKey: "demoScreen"))
            return
        }
        #endif
        devices = DeviceStore.load(from: defaults, hasCredentials: DeviceSession.hasCredentials)
        for record in devices { makeSession(record) }
        // One device behaves as before the list existed: straight to its
        // screen; with several, the one last on screen comes back.
        focusedID = DeviceStore.loadFocused(from: defaults, in: devices)
        updateAutoWake()
        startNetworkMonitor()
        for session in sessions.values {
            Task { await session.connect(password: nil) }
        }
        // A task followed before a relaunch (on 本机 the daemon may have
        // launched this app to ask a question).
        agent.resume()
        #if DEBUG
        // UI checks on the simulator: `-address <url> -password <pw>`, or
        // `-pair <QR text>` standing in for a scan (the simulator has no camera).
        if defaults.bool(forKey: "grid") { focusedID = nil }
        // `-sync YES`: every saved phone in sync, the first one leading.
        if defaults.bool(forKey: "sync"), let lead = devices.first?.id {
            startSync(lead: lead, followers: devices.map(\.id))
        }
        if defaults.bool(forKey: "edit"), let id = focusedID { editing = .init(id: id) }
        if defaults.bool(forKey: "scan") { scanning = true }
        // `-shareView <invite link>`: watch a shared screen without scanning.
        if let text = defaults.string(forKey: "shareView"), let invite = ShareInvite.parse(text) { openShare(invite) }
        // `-agent YES`: the Agent screen, aimed at the device just added
        // (if any).
        let agentScreen = defaults.bool(forKey: "agent")
        if let scanned = defaults.string(forKey: "pair"), let link = PairLink.parse(scanned) {
            Task {
                await pair(link)
                if agentScreen { openAgent() }
            }
        } else if let address = defaults.string(forKey: "address"),
                  let password = defaults.string(forKey: "password"), !password.isEmpty {
            Task {
                await add(address: address, password: password)
                if agentScreen { openAgent() }
            }
        } else if agentScreen {
            openAgent()
        }
        #endif
    }

    var focused: DeviceSession? { focusedID.flatMap { sessions[$0] } }

    func session(_ id: UUID) -> DeviceSession? { sessions[id] }

    /// Devices shown as tiles, in list order.
    var gridSessions: [DeviceSession] {
        devices.filter(\.showInGrid).compactMap { sessions[$0.id] }
    }

    func startDemo() {
        demo = DemoSession()
        if demo == nil { addError = String(localized: "演示内容缺失，请重新安装 App") }
    }

    @discardableResult
    private func makeSession(_ record: DeviceRecord) -> DeviceSession {
        let session = DeviceSession(record: record)
        prepare(session)
        sessions[record.id] = session
        return session
    }

    /// Settings every session gets, however it was created.
    private func prepare(_ session: DeviceSession) {
        session.videoPreference = videoPreference
        session.onCellular = onCellular
        session.onIdentity = { [weak self] id, phone in self?.notePhone(phone, for: id) }
    }

    /// Remember what the phone calls itself, so the list names it offline too.
    func notePhone(_ phone: PhoneIdentity, for id: UUID) {
        guard let index = devices.firstIndex(where: { $0.id == id }), devices[index].phone != phone else { return }
        devices[index].phone = phone
        persist()
    }

    private func persist() {
        DeviceStore.save(devices, to: defaults)
    }

    // MARK: adding and removing

    /// Pair from a scanned QR code. The scanned Mac is saved whatever
    /// happens: when the code cannot be traded now (the Mac is unreachable
    /// from here), the device keeps the code and tries it again for as long
    /// as it lives (5 min); after that it asks for the password or a new
    /// scan. Scanning a device already in the list refreshes its pairing
    /// instead of adding a twin.
    @discardableResult
    func pair(_ link: PairLink) async -> AddOutcome {
        await TailcatRoute.of(link.base)?.offer(link.tailcat)
        return await pairing(base: link.base, retryCode: link.code) { client in try await client.pair(code: link.code) }
    }

    /// Connects a Mac signed in to the same account: no scan, the daemon
    /// takes this account's token instead of a pairing code.
    @discardableResult
    func pair(account mac: AccountDevice) async -> AddOutcome {
        // The account token only travels over HTTPS (its relay or public address).
        let candidates = mac.accountPairAddresses
        // A Mac saved before under one of those addresses keeps its entry.
        let known = candidates.first { url in devices.contains { $0.address == url.absoluteString } }
        guard let base = known ?? candidates.first else {
            let message = mac.daemonAddresses.isEmpty
                ? String(localized: "这台 Mac 还没有可用的地址。确认它上面的 iphone-use 在运行。")
                : String(localized: "这台 Mac 只有局域网地址，账号登录信息不能明文发过去。请扫码连接，或让它的 iphone-use 打开中继后再试。")
            let outcome = AddOutcome.rejected(message, canSaveAnyway: false)
            addError = Self.message(outcome)
            return outcome
        }
        let isNew = !devices.contains { $0.address == base.absoluteString }
        let outcome = await pairing(base: base, retryCode: nil) { client in
            let token = try await AccountModel.shared.accessToken()
            return try await client.pair(accountToken: token)
        }
        if isNew, let record = devices.first(where: { $0.address == base.absoluteString }) {
            rename(record.id, to: mac.name)
        }
        return outcome
    }

    private func pairing(base: URL, retryCode: String?,
                         redeem: @escaping (DaemonClient) async throws -> String) async -> AddOutcome {
        adding = true
        addError = nil
        defer { adding = false }
        let address = base.absoluteString
        // A Mac paired before has to prove itself where the code leads from
        // another network (see `TailcatRoute.open`).
        let client = DaemonClient(base: base, lanKey: DeviceSession.savedLANKey(address))
        let (list, record) = DeviceStore.upsert(address, into: devices)
        let existing = sessions[record.id]
        let session = existing ?? DeviceSession(record: record)
        prepare(session)
        if existing == nil {
            devices = list
            sessions[record.id] = session
            persist()
        }
        if record.isThisPhone {
            // 本机 is not driven from a screen of itself: it gets goals on
            // the Agent screen.
            agent.targetID = record.id
        } else {
            focusedID = record.id
        }
        if session.phase != .connected { session.phase = .connecting }
        do {
            let token = try await redeem(client)
            // Kept before anything else can fail: the code is spent now.
            Keychain.save(password: token, for: DeviceSession.deviceAccount(address))
            session.pendingPair = nil
            try await session.adopt(client)
            if record.isThisPhone {
                show(String(localized: "本机已配对，可以让 agent 在这台 iPhone 上做事了"))
                await agent.refreshHistory()
                return .connected(record.id)
            }
            if existing != nil { show(String(localized: "已更新「\(session.name)」的配对")) }
            return .connected(record.id)
        } catch {
            let problem = ConnectProblem(error)
            if session.phase == .connected {
                // A working device stays as it was; only the new scan failed.
                show(problem.sentence)
                return .saved(record.id, problem)
            }
            if problem.retryable, let retryCode {
                session.pendingPair = .init(code: retryCode, scannedAt: Date())
            }
            session.fail(problem)
            show(String(localized: "已保存这台 Mac，但现在没连上：\(problem.title)"))
            return .saved(record.id, problem)
        }
    }

    /// Add a device by address and control password. It is saved even when
    /// the Mac cannot be reached right now (it retries on its own); only a
    /// password the Mac refused, or an address that is not iphone-use, is
    /// sent back to the form. A pasted pairing link pairs instead.
    @discardableResult
    func add(address typed: String, password: String, saveAnyway: Bool = false) async -> AddOutcome {
        addError = nil
        guard let input = AddressInput(typed) else {
            let outcome = AddOutcome.rejected(ConnectProblem.badAddress.sentence,
                                              canSaveAnyway: false)
            addError = Self.message(outcome)
            return outcome
        }
        let base: URL
        switch input {
        case let .pair(link):
            return await pair(link)
        case let .address(url):
            base = url
        }
        adding = true
        defer { adding = false }
        let (list, record) = DeviceStore.upsert(base.absoluteString, into: devices)
        let existing = sessions[record.id]
        let session = existing ?? DeviceSession(record: record)
        prepare(session)
        let keep = {
            if existing == nil {
                // The phone may have named itself while connecting, before
                // the record was in the list.
                self.devices = list.map { $0.id == record.id ? session.record : $0 }
                self.sessions[record.id] = session
                self.persist()
            }
            self.focusedID = record.id
        }
        if saveAnyway {
            DeviceSession.savePassword(password, for: record.address)
            keep()
            await session.connect(password: nil)
            return session.phase == .connected ? .connected(record.id) : .saved(record.id, Self.problem(of: session))
        }
        await session.connect(password: password)
        if Task.isCancelled {
            if existing == nil { session.disconnect() }
            return .rejected(String(localized: "已取消"), canSaveAnyway: false)
        }
        if session.phase == .connected {
            keep()
            return .connected(record.id)
        }
        let problem = Self.problem(of: session)
        switch problem {
        case .wrongPassword, .badAddress:
            let outcome = AddOutcome.rejected(problem.sentence, canSaveAnyway: false)
            if existing == nil { session.disconnect() } else { await session.connect(password: nil) }
            addError = Self.message(outcome)
            return outcome
        case .notIphoneUse:
            let outcome = AddOutcome.rejected(problem.sentence, canSaveAnyway: true)
            if existing == nil { session.disconnect() }
            addError = Self.message(outcome)
            return outcome
        default:
            // Unreachable, asleep, locked out, a server error: keep it, with
            // the typed password, and let it retry.
            DeviceSession.savePassword(password, for: record.address)
            keep()
            return .saved(record.id, problem)
        }
    }

    /// Change a saved device's name, address or password. A new address
    /// keeps the device's pairing and LAN routes; an empty password keeps the
    /// saved one. A password the Mac refuses is not saved.
    @discardableResult
    func update(_ id: UUID, name: String, address typed: String, password: String) async -> AddOutcome {
        guard let index = devices.firstIndex(where: { $0.id == id }), let session = sessions[id] else {
            return .rejected(String(localized: "这台设备已经不在列表里了"), canSaveAnyway: false)
        }
        guard let base = DaemonClient.parse(address: typed) else {
            return .rejected(ConnectProblem.badAddress.sentence, canSaveAnyway: false)
        }
        let address = base.absoluteString
        if let other = DeviceStore.conflict(address, in: devices, except: id) {
            return .rejected(String(localized: "这个地址已经保存为「\(other.displayName)」"), canSaveAnyway: false)
        }
        adding = true
        defer { adding = false }
        let old = devices[index].address
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        if !DeviceStore.same(old, address) {
            session.disconnect()
            guard DeviceSession.moveCredentials(from: old, to: address) else {
                return .rejected(String(localized: "连接信息未能保存，请解锁这台手机后重试。原来的登录信息已保留。"), canSaveAnyway: false)
            }
            devices[index].address = address
        }
        // An empty name, or the old default left as it was, follows the address.
        devices[index].name = trimmed.isEmpty || trimmed == DeviceStore.defaultName(for: old)
            ? DeviceStore.defaultName(for: address) : trimmed
        session.record = devices[index]
        persist()
        if password.isEmpty {
            await session.connect(password: nil)
        } else {
            await session.connect(password: password)
            let problem = Self.problem(of: session)
            if session.phase != .connected, problem == .wrongPassword {
                // Keep what worked before: reconnect with the saved credentials.
                await session.connect(password: nil)
                return .rejected(problem.sentence, canSaveAnyway: false)
            }
            if session.phase != .connected {
                DeviceSession.savePassword(password, for: address)
            }
        }
        focusedID = id
        return session.phase == .connected ? .connected(id) : .saved(id, Self.problem(of: session))
    }

    private static func problem(of session: DeviceSession) -> ConnectProblem {
        if case let .failed(problem) = session.phase { return problem }
        return .unreachable(.other)
    }

    static func message(_ outcome: AddOutcome) -> String? {
        switch outcome {
        case .connected: return nil
        case let .saved(_, problem): return problem.sentence
        case let .rejected(message, _): return message
        }
    }

    /// The name a pairing link's Mac is already saved under, if it is.
    func savedName(for link: PairLink) -> String? {
        DeviceStore.conflict(link.base.absoluteString, in: devices)?.displayName
    }

    func handle(url: URL) {
        if url.scheme == "iphoneuse", url.host == "assistant" {
            agentOpen = false; assistantNavigationRequest = UUID(); return
        }
        if url.scheme == "iphoneuse", url.host == "agent" {
            openAgent()
            agent.resume()
            return
        }
        if let invite = ShareInvite.parse(url.absoluteString) {
            openShare(invite)
            return
        }
        guard let link = PairLink.parse(url.absoluteString) else { return }
        pendingLink = link
    }

    func openShare(_ invite: ShareInvite) {
        shareInvite = ShareInviteItem(invite: invite)
    }

    func confirmPendingLink() {
        guard let link = pendingLink else { return }
        pendingLink = nil
        Task { await pair(link) }
    }

    func rename(_ id: UUID, to name: String) {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let index = devices.firstIndex(where: { $0.id == id }) else { return }
        devices[index].name = trimmed.isEmpty ? DeviceStore.defaultName(for: devices[index].address) : trimmed
        sessions[id]?.record = devices[index]
        persist()
    }

    func setShowInGrid(_ id: UUID, _ shown: Bool) {
        guard let index = devices.firstIndex(where: { $0.id == id }) else { return }
        devices[index].showInGrid = shown
        sessions[id]?.record = devices[index]
        persist()
    }

    func move(from source: IndexSet, to destination: Int) {
        devices.move(fromOffsets: source, toOffset: destination)
        persist()
    }

    /// Forget a device: its credentials, its session and its place in sync.
    func remove(_ id: UUID) {
        agent.forget(device: id)
        sessions[id]?.forget()
        sessions[id] = nil
        devices.removeAll { $0.id == id }
        if focusedID == id { focusedID = nil }
        if var group = sync {
            group.followers.removeAll { $0 == id }
            sync = group.lead == id ? nil : group
        }
        persist()
        updateAutoWake()
    }

    // MARK: app lifecycle

    func becameActive() {
        for session in sessions.values {
            // First: the network may have changed meanwhile, and leaving
            // `suspended` opens the stream at once.
            session.becameActive()
            session.suspended = false
            // A device whose session died while away is retried on return.
            Task { await session.retryIfWaiting() }
        }
        agent.resume()
    }

    /// Open the Agent screen, aimed at the device on screen (else 本机).
    func openAgent() {
        agent.chooseDefaultTarget()
        agentOpen = true
    }

    /// Pull to refresh: every waiting device tries again now, every
    /// connected one reads its status.
    func refreshAll() async {
        // All at once (one slow Mac must not hold up the others).
        let tasks = sessions.values.map { session in
            Task { @MainActor in
                if session.phase == .connected {
                    await session.refreshStatus()
                } else {
                    await session.retryIfWaiting()
                }
            }
        }
        for task in tasks { await task.value }
    }

    /// The network came back (or changed): devices waiting on it retry at once.
    private func startNetworkMonitor() {
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { [weak self] path in
            let satisfied = path.status == .satisfied
            let cellular = path.usesInterfaceType(.cellular) && !path.usesInterfaceType(.wifi)
                && !path.usesInterfaceType(.wiredEthernet)
            Task { @MainActor in
                guard let self else { return }
                let cameBack = satisfied && !self.online
                self.online = satisfied
                if self.onCellular != cellular {
                    self.onCellular = cellular
                    for session in self.sessions.values { session.onCellular = cellular }
                }
                if cameBack {
                    for session in self.sessions.values { Task { await session.retryIfWaiting() } }
                }
            }
        }
        monitor.start(queue: .main)
        pathMonitor = monitor
    }

    /// Background: every stream closes, so no daemon counts this app as a
    /// viewer and idle release works as if the app were closed.
    func enteredBackground() {
        for session in sessions.values { session.suspended = true }
    }

    // MARK: sync

    /// Start sync with `lead` driving `followers`. Each member that was
    /// idle-released is woken once, since driving it is the point.
    func startSync(lead: UUID, followers: [UUID]) {
        let group = SyncGroup(lead: lead, followers: followers.filter { $0 != lead && sessions[$0] != nil })
        guard sessions[lead] != nil, !group.followers.isEmpty else { return }
        sync = group
        focusedID = lead
        updateAutoWake()
    }

    func stopSync() {
        sync = nil
        focusedID = nil
        updateAutoWake()
    }

    /// Only the device on screen (and, in sync, every member) may be woken
    /// automatically; other tiles leave their phones to idle release.
    private func updateAutoWake() {
        let members = Set(sync?.members ?? [])
        for (id, session) in sessions {
            session.autoWakeAllowed = id == focusedID || members.contains(id)
        }
    }

    /// `dispatch`, finishing once every phone answered (typed text keeps
    /// its order).
    func perform(_ action: PhoneAction, from origin: DeviceSession) async {
        guard let group = sync, group.lead == origin.id else {
            await origin.perform(action)
            return
        }
        let members = group.members.compactMap { sessions[$0] }
        await fanOut(to: members) { client in await client.deliver(action) }
    }

    /// One gesture from the screen of `origin`. Outside sync, or from a
    /// device that is not the lead, it drives that device alone; from the
    /// lead it goes to every member at once.
    func dispatch(_ action: PhoneAction, from origin: DeviceSession) {
        guard let group = sync, group.lead == origin.id else {
            origin.send(action)
            return
        }
        let members = group.members.compactMap { sessions[$0] }
        Task { await fanOut(to: members) { client in await client.deliver(action) } }
    }

    /// Run `operation` on every session at once and show each result on its
    /// tile. Members that cannot take it (not connected, not drivable, held
    /// by another owner) are skipped and marked without sending anything.
    /// Nothing is retried: `outcomeUnknown` may have landed.
    ///
    /// Phase 2 (step sync) plugs in here: an operation that runs a saved flow
    /// on each daemon and reports per-device progress (see the PR's design note).
    func fanOut(to members: [DeviceSession],
                _ operation: @escaping @Sendable (DaemonClient) async -> DeliveryOutcome) async {
        var running: [(DeviceSession, DaemonClient)] = []
        for session in members {
            if let refusal = session.preflight() {
                session.note(refusal)
            } else if let client = session.client {
                running.append((session, client))
            }
        }
        let byID = Dictionary(uniqueKeysWithValues: running.map { ($0.0.id, $0.0) })
        await withTaskGroup(of: (UUID, DeliveryOutcome).self) { group in
            for (session, client) in running {
                let id = session.id
                group.addTask { (id, await operation(client)) }
            }
            for await (id, outcome) in group {
                guard let session = byID[id] else { continue }
                session.note(outcome)
                Task { await session.settle(outcome, announce: false) }
            }
        }
    }

    /// Wake every sync member that is idle-released or handed back.
    func connectAll(_ ids: [UUID]) {
        for id in ids {
            guard let session = sessions[id], let status = session.status,
                  status.released || status.humanHandoff else { continue }
            session.connectPhone()
        }
    }

    func show(_ message: String) {
        toast = message
        Task {
            try? await Task.sleep(for: .seconds(3))
            if toast == message { toast = nil }
        }
    }
}
