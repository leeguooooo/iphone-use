// The iphone-use daemon, hosted inside the runner (crates/ios-embed, linked only when build.sh
// is given IPU_EMBED_LIB). It serves the agent API on the phone's own 127.0.0.1, against this
// runner, so an app on the phone can hand it a goal with no Mac in the request path. The runner
// is the one process on the phone that keeps running while another app is in front.
//
// The entry points are looked up at run time: a runner built without the library starts and
// serves exactly as before, with `daemon.linked = false` in /status.

import Darwin
import Foundation

enum RunnerDaemon {
  static let defaultPort: UInt16 = 8787

  private typealias Start = @convention(c) (
    UnsafePointer<CChar>?, UInt16, UInt16, UInt16, UnsafePointer<CChar>?, UnsafePointer<CChar>?, UnsafePointer<CChar>?
  ) -> Int32
  private typealias State = @convention(c) () -> Int32
  private typealias ErrorText = @convention(c) () -> UnsafePointer<CChar>?
  private typealias PairCode = @convention(c) (UnsafeMutablePointer<CChar>?, Int) -> Int32

  private static func symbol<T>(_ name: String, as: T.Type) -> T? {
    guard let pointer = dlsym(UnsafeMutableRawPointer(bitPattern: -2), name) else { return nil }  // RTLD_DEFAULT
    return unsafeBitCast(pointer, to: T.self)
  }

  static var linked: Bool {
    symbol("ipu_daemon_start_runner", as: Start.self) != nil || symbol("ipu_daemon_start", as: Start.self) != nil
  }
  // A matching embedded daemon attributes activity to paired agent calls.
  // Runner-internal probes never participate in this clock.
  static var connectBackIdle: Bool? {
    guard let idle = symbol("ipu_daemon_connect_back_idle", as: State.self) else { return nil }
    return idle() != 0
  }

  private(set) static var port: UInt16?
  private(set) static var startRefusal: String?

  /// Missing sharing metadata means off; malformed present values fail closed.
  static func documentsMayBeShared(bundle: Bundle = .main) -> Bool {
    guard let value = bundle.object(forInfoDictionaryKey: "UIFileSharingEnabled") else { return false }
    return (value as? Bool) != false
  }

  /// Starts the daemon unless IPU_DAEMON_PORT=0. Returns at once; the daemon runs on its own
  /// thread (never this one: main serves the runner commands the daemon sends).
  static func start(environment: [String: String], runnerPort: UInt16, mjpegPort: UInt16,
                    fileSharingEnabled: Bool = RunnerDaemon.documentsMayBeShared()) {
    startRefusal = nil
    let port = environment["IPU_DAEMON_PORT"].flatMap { UInt16($0) } ?? defaultPort
    guard port > 0 else {
      NSLog("ipu-runner: embedded daemon off (IPU_DAEMON_PORT=0)")
      return
    }
    let preferred = symbol("ipu_daemon_start_runner", as: Start.self)
    // An older library is compatible only while Documents is private. Never
    // let a shared Documents file become trusted pairing/relay control input.
    guard let start = preferred ?? (fileSharingEnabled ? nil : symbol("ipu_daemon_start", as: Start.self)) else {
      if fileSharingEnabled && linked {
        let reason = "runner_update_required: Files sharing requires private daemon control storage"
        startRefusal = reason
        NSLog("ipu-runner: %@", reason)
      } else {
        NSLog("ipu-runner: embedded daemon not linked")
      }
      return
    }
    // The agent token defaults to the runner's own token: whoever may drive the runner may
    // drive its daemon, and nobody else (any app on the phone can reach loopback).
    let runnerToken = environment["IPU_RUNNER_TOKEN"]
    let agentToken = environment["IPU_DAEMON_TOKEN"] ?? runnerToken
    let password = environment["IPU_DAEMON_PASSWORD"]
    // Loopback unless a developer opens it (IPU_DAEMON_HOST=0.0.0.0) to reach it from a Mac.
    let host = environment["IPU_DAEMON_HOST"]
    let result = withOptionalCString(host) { host in withOptionalCString(runnerToken) { runner in
      withOptionalCString(agentToken) { agent in
        withOptionalCString(password) { pass in
          start(host, port, runnerPort, mjpegPort, runner, agent, pass)
        }
      }
    } }
    self.port = port
    NSLog("ipu-runner: embedded daemon start on %@:%d → %d", host ?? "127.0.0.1", Int(port), Int(result))
  }

  static func statusValue() -> [String: Any] {
    var value: [String: Any] = ["linked": linked]
    if let startRefusal {
      value["state"] = "blocked"
      value["error"] = startRefusal
      return value
    }
    guard let state = symbol("ipu_daemon_state", as: State.self) else { return value }
    let code = state()
    value["state"] = ["not_started", "serving", "failed"][Int(max(0, min(2, code)))]
    if let port { value["port"] = Int(port) }
    if let text = symbol("ipu_daemon_error", as: ErrorText.self)?(), code == 2 {
      value["error"] = String(cString: text)
    }
    return value
  }

  /// `POST /daemon/pair-code`: a one-time code from the daemon's own pairing, for the iPhone app
  /// on this phone (the Mac turns it into `iphoneuse://pair?u=http://127.0.0.1:<port>&c=<code>`).
  /// Signed like every runner request, so only whoever drives this runner can mint one.
  static func pairCodeResponse() -> HTTPResponse {
    guard let pairCode = symbol("ipu_daemon_pair_code", as: PairCode.self) else {
      return .error(503, "daemon not linked", "this runner was built without the on-phone daemon")
    }
    var buffer = [CChar](repeating: 0, count: 128)
    let length = buffer.withUnsafeMutableBufferPointer { pairCode($0.baseAddress, $0.count) }
    guard length > 0 else {
      return .error(503, "daemon not serving", "the on-phone daemon is not serving (see daemon in /status)")
    }
    let code = String(cString: buffer)
    return .value(["code": code, "port": Int(port ?? defaultPort)])
  }

  private static func withOptionalCString<R>(_ value: String?, _ body: (UnsafePointer<CChar>?) -> R) -> R {
    guard let value else { return body(nil) }
    return value.withCString { body($0) }
  }
}

// Opt-in only. A normal, host-managed test has a per-launch token and never
// reads the standalone pairing. Its existing daemon and relay settings win.
struct RunnerConnectBack: Codable {
  let origin: String
  let id: String
  let key: String
  static let importPath = "Library/Application Support/iphone-use-connect-back.json"

  static func resolve(_ environment: [String: String], home: URL) throws -> Self? {
    guard environment["IPU_RUNNER_TOKEN"] == nil else { return nil }
    let file = home.appendingPathComponent(importPath)
    guard FileManager.default.fileExists(atPath: file.path) else { return nil }
    let info = try file.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey])
    guard info.isRegularFile == true, info.isSymbolicLink != true, (info.fileSize ?? 0) <= 4 * 1024 * 1024,
          file.resolvingSymlinksInPath().path == home.resolvingSymlinksInPath().appendingPathComponent(importPath).path
    else { throw Failure.invalidPairing }
    let data = try Data(contentsOf: file)
    // Early drafts kept a second copy. Never leave a usable legacy key on
    // disk after an upgrade or a local forget. Do not follow a redirected path.
    let legacyPath = "Library/Application Support/iphone-use/connect-back/relay-identity.json"
    let legacy = home.appendingPathComponent(legacyPath)
    if FileManager.default.fileExists(atPath: legacy.path) {
      let info = try legacy.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey])
      guard info.isRegularFile == true, info.isSymbolicLink != true,
            legacy.resolvingSymlinksInPath().path == home.resolvingSymlinksInPath().appendingPathComponent(legacyPath).path
      else { throw Failure.invalidPairing }
      try FileManager.default.removeItem(at: legacy)
    }
    if data == Data("{}".utf8) { return nil }  // Explicitly forgotten.
    let p = try JSONDecoder().decode(Self.self, from: data)
    guard let u = URLComponents(string: p.origin), u.scheme == "https", u.host?.isEmpty == false,
          u.user == nil, u.password == nil, u.path.isEmpty, u.query == nil, u.fragment == nil,
          p.id.utf8.count == 32, p.key.utf8.count == 64,
          [p.id, p.key].allSatisfy({ $0.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) } })
    else { throw Failure.invalidPairing }
    return p
  }

  enum Failure: Error { case invalidPairing, missingDaemon, unavailable }

  // Never reopen an earlier pairing's daemon data, even after an upgrade
  // from a draft that supported persistent work. resolve validated the ID.
  var statePath: String { "Library/Application Support/iphone-use/connect-back/\(id)" }

  func prepareState(home: URL) throws -> URL {
    let fm = FileManager.default
    // Compare each component before using it as a parent. HOME itself may
    // be a symlink (/var on iOS), and the final directory may not exist yet.
    var folder = home.resolvingSymlinksInPath()
    for part in statePath.split(separator: "/") {
      folder.appendPathComponent(String(part), isDirectory: true)
      if !fm.fileExists(atPath: folder.path) {
        try fm.createDirectory(at: folder, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
      }
      let info = try folder.resourceValues(forKeys: [.isSymbolicLinkKey, .isDirectoryKey])
      guard info.isSymbolicLink != true, info.isDirectory == true else { throw Failure.invalidPairing }
    }
    return folder
  }

  func startEnvironment(home: URL) throws -> [String:String] {
    guard RunnerDaemon.linked, RunnerDaemon.connectBackIdle != nil else { throw Failure.missingDaemon }
    guard let rawHome = getenv("HOME") else { throw Failure.unavailable }
    let path = String(cString: rawHome) + "/" + statePath
    let fm = FileManager.default
    var folder = try prepareState(home: home)
    // Use the spelling of HOME seen by the daemon after verifying both paths.
    guard URL(fileURLWithPath: path).resolvingSymlinksInPath().path == folder.path
    else { throw Failure.invalidPairing }
    var flags = URLResourceValues()
    flags.isExcludedFromBackup = true
    var file = home.appendingPathComponent(Self.importPath)
    try file.setResourceValues(flags)
    try folder.setResourceValues(flags)
    try fm.setAttributes([.posixPermissions: 0o600], ofItemAtPath: file.path)
    #if os(iOS)
    try fm.setAttributes([.protectionKey: FileProtectionType.complete], ofItemAtPath: file.path)
    #endif
    // Pair identity scopes private state and the app snapshot, never a CoreDevice UDID.
    guard setenv("IPHONE_USE_PAIRED_ID", id, 1) == 0,
          setenv("IPHONE_USE_PAIRED_INVENTORY", file.path, 1) == 0,
          setenv("IPHONE_USE_STATE_DIR", path, 1) == 0,
          setenv("IPHONE_USE_RELAY_URL", origin, 1) == 0 else { throw Failure.unavailable }
    func randomSecret() -> String {
      var generator = SystemRandomNumberGenerator()
      return (0..<32).map { _ in String(format: "%02x", UInt8.random(in: 0...255, using: &generator)) }.joined()
    }
    return ["IPU_RUNNER_TOKEN": randomSecret(), "IPU_DAEMON_TOKEN": randomSecret(),
            "IPU_DAEMON_PASSWORD": randomSecret(), "IPU_DAEMON_HOST": "127.0.0.1"]
  }
}
