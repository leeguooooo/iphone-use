// WebDriverAgent-compatible routes, so the iphone-use daemon's RunnerClient (crates/server/src/runner.rs)
// can point IPHONE_USE_RUNNER_URL at this runner unchanged. Request and response shapes follow
// what RunnerClient sends and parses; element finds run over the private AX tree (RunnerElements.swift).

import Foundation
import UIKit
import XCTest

extension RunnerTests {
  /// POSTs that can change what is on screen (everything except session setup, settings and finds).
  static func mayChangeScreen(_ path: String) -> Bool {
    !(path == "/session" || path.hasSuffix("/appium/settings") || path.hasSuffix("/elements")
      || path.hasSuffix("/element") || path == "/shutdown")
  }

  /// Matches `parts` against a pattern such as "element/:id/attribute/:name"; returns the
  /// `:captures` in order.
  private func match(_ parts: [String], _ pattern: String) -> [String]? {
    let patternParts = pattern.split(separator: "/").map(String.init)
    guard patternParts.count == parts.count else { return nil }
    var captures: [String] = []
    for (expected, actual) in zip(patternParts, parts) {
      if expected.hasPrefix(":") {
        captures.append(actual)
      } else if expected != actual {
        return nil
      }
    }
    return captures
  }

  /// Answers runner routes, with or without a `/session/:sid` prefix (any sid is accepted).
  /// Returns nil for paths that are not runner routes, so the native routes get them.
  func routeRunner(_ request: HTTPRequest) throws -> HTTPResponse? {
    var parts = request.path.split(separator: "/").map(String.init)
    let method = request.method

    if parts == ["session"] {
      guard method == "POST" else { return nil }
      return try createSession(request)
    }
    if parts.first == "session", parts.count >= 2 {
      parts.removeFirst(2)
      if parts.isEmpty {
        switch method {
        case "DELETE":
          inputBinding = nil
          return .value(NSNull(), sessionId: Self.sessionID)
        case "GET": return .value(["sessionId": Self.sessionID, "capabilities": capabilities()], sessionId: Self.sessionID)
        default: return nil
        }
      }
    }

    switch method {
    case "GET":
      if match(parts, "wda/input-target") != nil { return try inputTarget(request) }
      if match(parts, "status") != nil { return .value(statusValue(), sessionId: Self.sessionID) }
      if match(parts, "source") != nil { return try source(request) }
      if let id = match(parts, "element/:id/ipu/subtree")?.first { return try elementSubtree(id, request) }
      if let id = match(parts, "element/:id/ipu/evidence")?.first { return try elementEvidence(id, request) }
      if match(parts, "screenshot") != nil { return try screenshot(request) }
      if match(parts, "window/size") != nil { return windowSize() }
      if match(parts, "window/rect") != nil {
        let size = windowSizePoints()
        return .value(["x": 0, "y": 0, "width": size.width, "height": size.height])
      }
      if match(parts, "appium/settings") != nil { return .value(runnerSettings) }
      if match(parts, "wda/locked") != nil {
        guard let locked = lockedOnMain() else {
          throw RunnerError.failed("the lock state could not be read")
        }
        return .value(locked)
      }
      if match(parts, "wda/settle") != nil { return settleScreen(request) }
      if match(parts, "wda/apps/list") != nil { return appsList() }
      if match(parts, "wda/activeAppInfo") != nil { return activeAppInfo() }
      if match(parts, "element/active") != nil { return try activeElement() }
      if match(parts, "alert/text") != nil { return try alertText() }
      if match(parts, "wda/alert/buttons") != nil { return try alertButtons() }
      if let id = match(parts, "element/:id/rect")?.first { return try elementRect(id) }
      if let captures = match(parts, "element/:id/attribute/:name") {
        return try elementAttribute(captures[0], captures[1])
      }
      if request.query["complete"] == "1", let id = match(parts, "element/:id/value")?.first {
        return try elementValue(id, request: request)
      }
      if let id = match(parts, "element/:id/text")?.first {
        let node = try freshNode(id)
        return .value(node.label ?? node.value ?? "")
      }
      if let id = match(parts, "element/:id/displayed")?.first {
        return .value(try freshNode(id).isVisible(screen: windowSizePoints()))
      }
      if let id = match(parts, "element/:id/enabled")?.first {
        guard let enabled = try freshNode(id).isEnabled else { throw RunnerError.failed("element enabled state unavailable") }
        return .value(enabled)
      }
      if let id = match(parts, "element/:id/selected")?.first {
        guard let selected = try freshNode(id).isSelected else { throw RunnerError.failed("element selected state unavailable") }
        return .value(selected)
      }
      if let id = match(parts, "element/:id/name")?.first { return .value(try freshNode(id).type) }
      return nil

    case "POST":
      if let id = match(parts, "ipu/element/:id/input-target")?.first { return try selectedInputTarget(id, request) }
      if match(parts, "ipu/system-capture") != nil {
        defer { IPURBridge.invalidateRequestCache() }
        return .value(IPURBridge.requestSystemScreenshot())
      }
      if match(parts, "appium/settings") != nil { return try updateSettings(request) }
      if match(parts, "actions") != nil { return try performActions(request) }
      if match(parts, "elements") != nil { return try findElements(request, from: nil) }
      if match(parts, "element") != nil { return try findElement(request, from: nil) }
      if let id = match(parts, "element/:id/elements")?.first { return try findElements(request, from: id) }
      if let id = match(parts, "element/:id/element")?.first { return try findElement(request, from: id) }
      if let id = match(parts, "element/:id/ipu/tap")?.first { return try checkedTapElement(id, request) }
      if let id = match(parts, "element/:id/click")?.first { return try clickElement(id) }
      if let id = match(parts, "element/:id/value")?.first { return try setElementValue(id, request) }
      if let id = match(parts, "element/:id/clear")?.first { return try clearElement(id, request) }
      if let captures = match(parts, "wda/element/:id/:action") {
        return try elementGesture(captures[0], captures[1], request)
      }
      if let id = match(parts, "wda/pickerwheel/:id/select")?.first { return try pickerWheelSelect(id, request) }
      if match(parts, "wda/pressButton") != nil { return try pressButton(request) }
      if match(parts, "wda/homescreen") != nil { return try home() }
      if match(parts, "wda/apps/launch") != nil || match(parts, "wda/apps/activate") != nil {
        return try launchApp(request)
      }
      if match(parts, "wda/apps/terminate") != nil { return try terminateApp(request) }
      if match(parts, "wda/paste") != nil { return try pasteOnce(request) }
      if match(parts, "wda/keys") != nil { return try runnerKeys(request) }
      if match(parts, "wda/keyboard/dismiss") != nil { return try dismissKeyboard(request) }
      if match(parts, "url") != nil { return try openURL(request) }
      if match(parts, "wda/lock") != nil { return try lockScreen() }
      if match(parts, "wda/unlock") != nil { return try unlockScreen() }
      if match(parts, "alert/accept") != nil { return try alertPress(request, accept: true) }
      if match(parts, "alert/dismiss") != nil { return try alertPress(request, accept: false) }
      return nil

    case "DELETE":
      return nil

    default:
      return nil
    }
  }

  // MARK: - Session

  private func capabilities() -> [String: Any] {
    #if targetEnvironment(simulator)
    let volumeButtons = false
    #else
    let volumeButtons = true
    #endif
    let guardedInput = IPURBridge.textSynthesisAvailable()
    return [
      "device": UIDevice.current.userInterfaceIdiom == .pad ? "ipad" : "iphone",
      "sdkVersion": Self.systemVersion,
      "ipu:timedDragPath": true,
      "ipu:valueRead": true,
      "ipu:elementSubtree": true,
      "ipu:elementEvidence": true,
      "ipu:guardedInput": guardedInput,
      "ipu:selectedInputTarget": guardedInput && IPURBridge.focusRecoveryAvailable(),
      "ipu:inputContinuation": guardedInput,
      "ipu:volumeButtons": volumeButtons,
      "ipu:systemCaptureRequest": IPURBridge.systemScreenshotAvailable(),
      "browserName": NSNull(),
      "CFBundleIdentifier": NSNull(),
    ]
  }

  private func createSession(_ request: HTTPRequest) throws -> HTTPResponse {
    inputBinding = nil
    let body = (try? request.jsonObject()) ?? [:]
    let capabilities = body["capabilities"] as? [String: Any]
    let always = capabilities?["alwaysMatch"] as? [String: Any] ?? [:]
    let first = (capabilities?["firstMatch"] as? [[String: Any]])?.first ?? [:]
    let desired = body["desiredCapabilities"] as? [String: Any] ?? [:]
    let bundle = (always["bundleId"] ?? first["bundleId"] ?? desired["bundleId"]) as? String
    if let bundle, !bundle.isEmpty {
      _ = try activate(bundle)
    }
    let value: [String: Any] = ["sessionId": Self.sessionID, "capabilities": self.capabilities()]
    return .value(value, sessionId: Self.sessionID)
  }

  private func updateSettings(_ request: HTTPRequest) throws -> HTTPResponse {
    let body = try request.jsonObject()
    let settings = body["settings"] as? [String: Any] ?? [:]
    for (key, value) in settings {
      runnerSettings[key] = value
    }
    mjpeg?.apply(settings)
    return .value(runnerSettings)
  }

  // MARK: - Trees

  /// The foreground app's tree with live AX elements on every node.
  func foregroundTree(_ target: Foreground? = nil) throws -> UINode {
    let target = target ?? foreground()
    if let element = try target.checkedElement() {
      let started = ProcessInfo.processInfo.systemUptime
      let rawTree = IPURBridge.runnerTree(
        forAXElement: element, maxDepth: Self.defaultMaxDepth, maxNodes: Self.defaultMaxNodes,
        extensionCallLimit: Self.defaultExtensionCalls,
        rememberKey: target.pid > 0 ? String(target.pid) : nil, includeElements: true)
      let tree = landscapeTree(rawTree, target: target, bounded: false, includeElements: true,
        allowRetry: ProcessInfo.processInfo.systemUptime - started < 1)
      if (tree[IPURTreeOkKey] as? Bool) == true, let root = tree[IPURTreeRootKey] as? [String: Any] {
        return UINode(raw: root, parent: nil, pid: target.pid, treeComplete: (tree[IPURTreeTruncatedKey] as? Bool) == false)
      }
      NSLog("ipu-runner: element tree via private AX failed: %@", tree[IPURTreeErrorKey] as? String ?? "?")
    }
    let application = try target.checkedApplication()
    var snapshot: XCUIElementSnapshot?
    var failure: Error?
    IPURBridge.performWithoutQuiescence(application) {
      do { snapshot = try application.snapshot() } catch { failure = error }
    }
    guard let snapshot else {
      throw RunnerError.failed("cannot read the foreground tree: \(failure.map { String(describing: $0) } ?? "no snapshot")")
    }
    let tree = IPURBridge.runnerTree(forSnapshot: snapshot as AnyObject, maxNodes: Self.defaultMaxNodes, includeElements: true)
    guard let root = tree[IPURTreeRootKey] as? [String: Any] else {
      throw RunnerError.failed(tree[IPURTreeErrorKey] as? String ?? "snapshot serialization failed")
    }
    return UINode(raw: root, parent: nil, pid: target.pid, treeComplete: (tree[IPURTreeTruncatedKey] as? Bool) == false)
  }

  /// SpringBoard's tree when SpringBoard is active but not the chosen foreground app (a banner,
  /// a system sheet over an app), else nil.
  private func springBoardTreeIfRelevant(foregroundPID: Int32) -> UINode? {
    guard let springBoard = IPURBridge.systemApplicationElement() else { return nil }
    let pid = IPURBridge.pid(forAXElement: springBoard)
    guard pid > 0, pid != foregroundPID,
          IPURBridge.activeApplicationPIDs().contains(NSNumber(value: pid))
    else { return nil }
    let tree = IPURBridge.runnerTree(
      forAXElement: springBoard, maxDepth: Self.defaultMaxDepth, maxNodes: Self.defaultMaxNodes,
      extensionCallLimit: 0, rememberKey: String(pid), includeElements: true)
    guard let root = tree[IPURTreeRootKey] as? [String: Any] else { return nil }
    return UINode(raw: root, parent: nil, pid: pid, treeComplete: (tree[IPURTreeTruncatedKey] as? Bool) == false)
  }

  /// Re-snapshots a registered element. `depth` 1 reads the element alone (fresh rect/value);
  /// larger depths read its subtree. Elements without a live AX element answer from the stored
  /// node. A live element that cannot be read any more is stale (404, as runner).
  func freshNode(_ id: String, depth: Int = 1) throws -> UINode {
    guard let stored = elements.node(id) else { throw RunnerError.staleElement(id) }
    guard let axElement = stored.axElement else { return stored }
    let tree = IPURBridge.runnerTree(
      forAXElement: axElement, maxDepth: depth, maxNodes: depth == 1 ? 1 : Self.defaultMaxNodes,
      extensionCallLimit: depth > 1 ? Self.defaultExtensionCalls : 0, rememberKey: nil,
      includeElements: true)
    guard (tree[IPURTreeOkKey] as? Bool) == true, let root = tree[IPURTreeRootKey] as? [String: Any] else {
      NSLog("ipu-runner: element %@ re-read failed: %@", id, tree[IPURTreeErrorKey] as? String ?? "?")
      throw RunnerError.staleElement(id)
    }
    let node = UINode(raw: root, parent: nil, pid: stored.pid, treeComplete: (tree[IPURTreeTruncatedKey] as? Bool) == false)
    // A zero frame on a re-read means the element left the hierarchy.
    if node.rect == .zero, stored.rect != .zero { throw RunnerError.staleElement(id) }
    return node
  }

  /// A scoped read must have a live handle. Never return a cached prefix or
  /// fall back to a public app snapshot when private AX is unavailable.
  private func liveElement(_ id: String) throws -> UINode {
    guard let stored = elements.node(id) else { throw RunnerError.staleElement(id) }
    guard let ax = stored.axElement else {
      throw RunnerError(status: 501, code: "unsupported operation", message: "element has no live AX handle")
    }
    guard ElementOwnership.live(current: IPURBridge.pid(forAXElement: ax), app: stored.pid,
        registered: elements.owner(id)) else { throw RunnerError.staleElement(id) }
    return stored
  }

  private func elementSubtree(_ id: String, _ request: HTTPRequest) throws -> HTTPResponse {
    func limit(_ key: String, fallback: Int, cap: Int) throws -> Int {
      guard let text = request.query[key] else { return fallback }
      guard let value = Int(text), (1...cap).contains(value) else {
        throw RunnerError.invalidArgument("\(key) must be in 1...\(cap)")
      }
      return value
    }
    let depth = try limit("max_depth", fallback: 8, cap: Self.defaultMaxDepth)
    let count = try limit("max_nodes", fallback: 256, cap: Self.defaultMaxNodes)
    let stored = try liveElement(id)
    let tree = IPURBridge.runnerTree(forAXElement: stored.axElement!, maxDepth: depth,
      maxNodes: count, extensionCallLimit: 0, rememberKey: nil)
    guard tree[IPURTreeOkKey] as? Bool == true, let root = tree[IPURTreeRootKey] as? [String: Any] else {
      throw RunnerError.failed("element subtree AX read unavailable; no whole-screen fallback")
    }
    let node = UINode(raw: root, parent: nil, pid: stored.pid)
    if node.rect == .zero, stored.rect != .zero { throw RunnerError.staleElement(id) }
    var headers = treeHeaders(tree, backend: "private-ax-subtree", pid: stored.pid)
    headers["X-IPU-Scope"] = "element"
    return .value(root, headers: headers)
  }

  private func observeElement(_ id: String, stability: Bool) throws -> (node: UINode, stable: Bool?, samples: Int) {
    _ = try liveElement(id)
    if !stability { return (try freshNode(id), nil, 1) }
    return try ElementFrameStability.observe(read: {
      IPURBridge.invalidateRequestCache()
      _ = try self.liveElement(id)
      return try self.freshNode(id)
    }, wait: { RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.025)) })
  }

  private func editableEvidence(_ node: UINode) -> Bool? {
    if let state = node.editableState { return state }
    guard let ax = node.axElement else { return nil }
    return IPURBridge.editableState(for: ax)?.boolValue
  }

  private func elementEvidence(_ id: String, _ request: HTTPRequest) throws -> HTTPResponse {
    guard request.query["stability"] == nil || ["0", "1"].contains(request.query["stability"]!) else {
      throw RunnerError.invalidArgument("stability must be 0 or 1")
    }
    let result = try observeElement(id, stability: request.query["stability"] == "1")
    return .value([
      "enabled": result.node.isEnabled.map { $0 as Any } ?? NSNull(),
      "editable": editableEvidence(result.node).map { $0 as Any } ?? NSNull(),
      "stable": result.stable.map { $0 as Any } ?? NSNull(),
      "rect": rectValue(result.node.rect), "samples": result.samples,
    ])
  }

  /// Only element-directed actions pay for shallow frame polling. No tree,
  /// screenshot, hittability query, or mutation is repeated here.
  private func actionNode(_ id: String, editing: Bool = false) throws -> UINode {
    let result = try observeElement(id, stability: true)
    try ElementFrameStability.requireState(result.node,
      editable: editing ? editableEvidence(result.node) : nil, editing: editing)
    guard result.stable == true else {
      throw RunnerError(status: 400, code: "invalid element state", message: "element frame is unstable or unavailable; nothing was sent")
    }
    return result.node
  }

  // MARK: - Finding elements

  private func locator(_ request: HTTPRequest) throws -> (using: String, value: String) {
    let body = try request.jsonObject()
    guard let using = body["using"] as? String, let value = body["value"] as? String else {
      throw RunnerError.invalidArgument("'using' and 'value' must be strings")
    }
    return (using, value)
  }

  private func findNodes(_ request: HTTPRequest, from id: String?) throws -> (nodes: [UINode], complete: Bool) {
    let (using, value) = try locator(request)
    let screen = windowSizePoints()
    if let id {
      let scope = try freshNode(id, depth: Self.defaultMaxDepth)
      return (try Locator.find(using: using, value: value, root: scope, screen: screen), scope.treeComplete)
    }
    let target = foreground()
    let root = try foregroundTree(target)
    let found = try Locator.find(using: using, value: value, root: root, screen: screen)
    if !found.isEmpty { return (found, root.treeComplete) }
    if let springBoard = springBoardTreeIfRelevant(foregroundPID: target.pid) {
      return (try Locator.find(using: using, value: value, root: springBoard, screen: screen), root.treeComplete && springBoard.treeComplete)
    }
    return ([], root.treeComplete)
  }

  private func findElements(_ request: HTTPRequest, from id: String?) throws -> HTTPResponse {
    let result = try findNodes(request, from: id)
    return .value(result.nodes.map { ElementReference.make(elements.register($0)) }, headers: [
      "X-IPU-Truncated": result.complete ? "0" : "1",
      "X-IPU-Tree-Complete": result.complete ? "1" : "0",
    ])
  }

  private func findElement(_ request: HTTPRequest, from id: String?) throws -> HTTPResponse {
    guard let node = try findNodes(request, from: id).nodes.first else {
      let (using, value) = (try? locator(request)) ?? ("?", "?")
      throw RunnerError.notFound("unable to find an element using '\(using)', value '\(value)'")
    }
    return .value(ElementReference.make(elements.register(node)))
  }

  private func activeElement() throws -> HTTPResponse {
    let root = try foregroundTree()
    let nodes = root.descendants()
    let focused = nodes.filter(\.isFocused)
    let inputs: Set<String> = [
      "XCUIElementTypeTextField", "XCUIElementTypeSecureTextField", "XCUIElementTypeTextView",
      "XCUIElementTypeSearchField",
    ]
    guard let node = focused.first(where: { inputs.contains($0.type) }) ?? focused.last else {
      guard root.treeComplete, nodes.allSatisfy({ $0.focusedState != nil }) else {
        throw RunnerError.failed("focused element state unavailable")
      }
      throw RunnerError.notFound("there is no focused element")
    }
    return .value(ElementReference.make(elements.register(node)))
  }

  /// Read-only capture; every subsequent chunk re-reads this retained AX handle.
  private func checkedReplacementTarget(_ token: String, original: UINode, requireFocus: Bool) throws -> UINode {
    IPURBridge.invalidateRequestCache()
    elements.prune()
    let current = try freshNode(token)
    guard let ax = current.axElement, ElementOwnership.live(current: IPURBridge.pid(forAXElement: ax),
        app: original.pid, registered: elements.owner(token)) else {
      throw RunnerError.failed("replacement original AX process unavailable")
    }
    if let refusal = InputTargetCheck.replacementRefusal(original: original, current: current,
        foregroundPID: foreground().pid, visible: current.isVisible(screen: windowSizePoints()),
        bindingMatches: inputBinding == token, requireFocus: requireFocus) {
      throw RunnerError.failed("\(refusal); replacement stopped")
    }
    IPURBridge.invalidateRequestCache()
    let finalPID = foreground().pid
    guard finalPID == original.pid, inputBinding == token else {
      throw RunnerError.failed("replacement app or binding changed during verification")
    }
    return current
  }

  private func replacementFocusPointAllowed(_ token: String, original: UINode, point: CGPoint) -> Bool {
    do {
      IPURBridge.invalidateRequestCache()
      let front = foreground()
      guard front.pid == original.pid, let application = front.element, let ax = original.axElement else { return false }
      let tree = timed("SelectedFocusScene") {
        IPURBridge.runnerTree(forAXElement: application, maxDepth: Self.defaultMaxDepth,
          maxNodes: 500, extensionCallLimit: Self.defaultExtensionCalls, rememberKey: nil, includeElements: true)
      }
      guard (tree[IPURTreeOkKey] as? NSNumber)?.boolValue == true,
            let truncated = tree[IPURTreeTruncatedKey] as? NSNumber, !truncated.boolValue,
            let raw = tree[IPURTreeRootKey] as? [String: Any] else { return false }
      let root = UINode(raw: raw, parent: nil, pid: front.pid)
      let matches = ([root] + root.descendants()).filter {
        $0.axElement.map { IPURBridge.sameAXElement($0, ax) } == true
      }
      guard matches.count == 1, let current = matches.first, current.rect.contains(point),
            InputTargetCheck.replacementRefusal(original: original, current: current,
              foregroundPID: front.pid, visible: current.isVisible(screen: windowSizePoints()),
              bindingMatches: inputBinding == token, requireFocus: false) == nil,
            !InputTargetCheck.focusPointOccluded(target: current, root: root, point: point) else { return false }
      _ = try checkedReplacementTarget(token, original: original, requireFocus: false)
      return true
    } catch { return false }
  }

  private func focusReplacementTarget(_ token: String, original: UINode) throws -> (node: UINode, tapped: Bool) {
    var before = try checkedReplacementTarget(token, original: original, requireFocus: false)
    if before.isFocused { return (before, false) }
    before = try actionNode(token, editing: true)
    _ = try checkedReplacementTarget(token, original: original, requireFocus: false)
    guard replacementFocusPointAllowed(token, original: original, point: before.center) else {
      throw RunnerError.failed("replacement original focus point occluded or scene unavailable; nothing was tapped")
    }
    guard let ax = before.axElement else { throw RunnerError.failed("replacement original AX handle unavailable") }
    if let error = IPURBridge.synthesizeFocusTap(forAXElement: ax, at: before.center, pid: before.pid,
        allowDispatch: { self.replacementFocusPointAllowed(token, original: original, point: before.center) }) {
      throw RunnerError.failed("replacement focus tap outcome unknown: \(error)")
    }
    let deadline = ProcessInfo.processInfo.systemUptime + 0.75
    repeat {
      let current = try checkedReplacementTarget(token, original: original, requireFocus: false)
      if current.isFocused {
        let confirmed = try checkedReplacementTarget(token, original: original, requireFocus: true)
        elements.renew(token, node: confirmed)
        return (confirmed, true)
      }
      RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.02))
    } while ProcessInfo.processInfo.systemUptime < deadline
    throw RunnerError.failed("replacement original field did not gain focus; no text was sent")
  }

  private func selectedInputTarget(_ id: String, _ request: HTTPRequest) throws -> HTTPResponse {
    let body = try request.jsonObject()
    guard Set(body.keys).isSubset(of: ["multiline"]),
          let multiline = body["multiline"] as? NSNumber,
          CFGetTypeID(multiline) == CFBooleanGetTypeID() else {
      throw RunnerError.invalidArgument("selected input target requires a multiline boolean; nothing was sent")
    }
    let original = try freshNode(id)
    guard ["XCUIElementTypeTextField", "XCUIElementTypeSearchField", "XCUIElementTypeTextView"].contains(original.type),
          !multiline.boolValue || original.type == "XCUIElementTypeTextView" else {
      throw RunnerError.invalidArgument("selected input target is not an eligible editable field; nothing was sent")
    }
    let token = elements.register(original)
    inputBinding = token
    do {
      _ = try focusReplacementTarget(token, original: original)
      let confirmed = try checkedReplacementTarget(token, original: original, requireFocus: true)
      elements.renew(token, node: confirmed)
      return .value(["token": token])
    } catch {
      inputBinding = nil
      throw RunnerError.failed("selected field focus could not be confirmed; outcome unknown; no automatic retry")
    }
  }

  private func inputTarget(_ request: HTTPRequest) throws -> HTTPResponse {
    inputBinding = nil
    func fields(_ root: UINode) throws -> [UINode] {
      guard root.treeComplete else {
        throw RunnerError.invalidArgument("input_target_tree_incomplete; nothing was sent")
      }
      return root.descendants().filter { $0.isFocused &&
        ["XCUIElementTypeTextField", "XCUIElementTypeSecureTextField", "XCUIElementTypeTextView",
         "XCUIElementTypeSearchField"].contains($0.type) }
    }
    let root = try foregroundTree()
    var focused = try fields(root)
    // Hosted web views can display the keyboard one frame before publishing
    // focus. Retry the read only, before binding or sending any text.
    if focused.isEmpty && root.pid > 0 && root.descendants().contains(where: { $0.type == "XCUIElementTypeKeyboard" }) {
      Thread.sleep(forTimeInterval: 0.12)
      IPURBridge.invalidateRequestCache()
      let next = try foregroundTree()
      guard next.pid == root.pid else {
        throw RunnerError.invalidArgument("input_target_ambiguous_or_missing; foreground changed; nothing was sent")
      }
      focused = try fields(next)
    }
    guard focused.count == 1, let node = focused.first else {
      throw RunnerError.invalidArgument("input_target_ambiguous_or_missing; nothing was sent")
    }
    try checkInputTarget(node)
    if request.query["multiline"] == "1", node.type != "XCUIElementTypeTextView" {
      throw RunnerError.invalidArgument("newline_requires_multiline_field; nothing was sent")
    }
    let token = elements.register(node)
    inputBinding = token
    return .value(["token": token])
  }

  private func checkInputTarget(_ node: UINode, requireFocus: Bool = true) throws {
    if let reason = InputTargetCheck.refusal(type: node.type, focused: node.isFocused || !requireFocus,
        enabled: node.isEnabled, pid: node.pid, foregroundPID: foreground().pid,
        live: node.axElement != nil) {
      throw RunnerError.invalidArgument("\(reason); nothing was sent")
    }
    if editableEvidence(node) == false {
      throw RunnerError.invalidArgument("input_target_not_editable; nothing was sent")
    }
  }

  private func checkedInputTarget(_ token: String, requireFocus: Bool = true) throws -> UINode {
    IPURBridge.invalidateRequestCache()
    elements.prune()
    guard inputBinding == token, let node = try? freshNode(token) else {
      throw RunnerError.invalidArgument("input_target_expired_or_invalidated; nothing was sent")
    }
    try checkInputTarget(node, requireFocus: requireFocus)
    return node
  }

  private func boundKeys(_ text: String, token: String, frequency: UInt) throws -> HTTPResponse {
    let node = try checkedInputTarget(token)
    if (text.contains("\n") || text.contains("\r")), node.type != "XCUIElementTypeTextView" {
      throw RunnerError.invalidArgument("newline_requires_multiline_field; nothing was sent")
    }
    let keyboard = text.isEmpty ? KeyboardSettle.Verdict.absent : waitForKeyboard()
    if keyboard == .wait {
      throw Self.keyboardNotReady
    }
    let before = Self.completeText(try? fullElementValue(token, limit: 32768))
    let path = try typeIntoFocus(text, frequency: frequency, mapKeys: false, targetPID: node.pid)
    // Only re-read the original bound field; never refocus, reselect or type
    // again. An OTP flow may legitimately move focus after accepting the text.
    var now: String?
    for sample in 0..<4 {
      if sample > 0 { Thread.sleep(forTimeInterval: 0.1) }
      let after: UINode
      do { after = try checkedInputTarget(token, requireFocus: false) }
      catch {
        inputBinding = nil
        throw RunnerError.failed("input target changed during typing; text outcome unknown; do not retry input")
      }
      elements.renew(token, node: after)
      now = Self.completeText(try? fullElementValue(token, limit: 32768))
      if let now, TypedTextCheck.landed(typed: text, before: before ?? "", after: now) {
        return .value(["verified": true], headers: ["X-IPU-Gesture": path, "X-IPU-Keyboard": keyboard.rawValue])
      }
    }
    if let before, let now {
      throw RunnerError.failed(
        "text_short: typed \(text.count) characters but the original field did not match (length change \(now.count - before.count)); text outcome unknown; read the field before typing again")
    }
    throw RunnerError.failed("text_unverified: original field value unavailable after typing; text outcome unknown; read before typing again")
  }

  /// Refused before any key: the daemon reads "nothing was sent" as safe to retry.
  static let keyboardNotReady = RunnerError(
    status: 400, code: "invalid element state",
    message: "keyboard_not_ready: the keyboard was still coming up after 2.5 s; nothing was sent")

  /// A full value read's text when it is complete; nil when it cannot prove anything.
  static func completeText(_ value: [String: Any]?) -> String? {
    guard let value, value["complete"] as? Bool == true else { return nil }
    return value["value"] as? String
  }

  // MARK: - Element reads

  private func rectValue(_ rect: CGRect) -> [String: Any] {
    ["x": rect.origin.x, "y": rect.origin.y, "width": rect.width, "height": rect.height]
  }

  private func elementRect(_ id: String) throws -> HTTPResponse {
    .value(rectValue(try freshNode(id).rect))
  }

  private func fullElementValue(_ id: String, limit: Int) throws -> [String: Any] {
    let node = try freshNode(id)
    guard node.type != "XCUIElementTypeSecureTextField" else {
      throw RunnerError.invalidArgument("secure_value_read_requires_human")
    }
    IPURBridge.invalidateRequestCache()
    guard node.pid > 0, node.pid == foreground().pid, let ax = node.axElement else {
      throw RunnerError.staleElement(id)
    }
    var error: NSString?
    guard let result = IPURBridge.readValue(for: ax, maxUTF16: UInt(limit), placeholder: node.placeholder, error: &error) else {
      throw RunnerError.unsupported(error.map { String($0) } ?? "full AX value read unavailable")
    }
    IPURBridge.invalidateRequestCache()
    let after = try freshNode(id)
    guard after.pid == foreground().pid, after.pid == node.pid,
          after.type == node.type, after.identifier == node.identifier,
          node.identifier != nil || after.label == node.label,
          after.type != "XCUIElementTypeSecureTextField" else {
      throw RunnerError.staleElement(id)
    }
    var value = result as [String: Any]
    let matchesPlaceholder = (value.removeValue(forKey: "_value_matches_placeholder") as? NSNumber)?.boolValue == true
    // Some providers return the placeholder as their raw Value for an empty
    // TextField. Require both live snapshots to be empty and the same placeholder;
    // literal user text equal to a placeholder must remain ordinary content.
    if matchesPlaceholder, ["XCUIElementTypeTextField", "XCUIElementTypeSearchField", "XCUIElementTypeTextView"].contains(node.type),
       (node.value ?? "").isEmpty, (after.value ?? "").isEmpty,
       node.placeholder == after.placeholder {
      value["value"] = ""
      value["complete"] = true; value["truncated"] = false
      value["utf16_length"] = 0; value["returned_utf16_length"] = 0
      value["placeholder_shown"] = true
    }
    return value
  }

  private func elementValue(_ id: String, request: HTTPRequest) throws -> HTTPResponse {
    let raw = request.query["max_utf16"]
    let limit = raw.flatMap(Int.init) ?? 32768
    guard raw == nil || Int(raw!) != nil, (1...65536).contains(limit) else {
      throw RunnerError.invalidArgument("max_utf16 must be 1...65536")
    }
    return .value(try fullElementValue(id, limit: limit))
  }

  private func elementAttribute(_ id: String, _ name: String) throws -> HTTPResponse {
    let node = try freshNode(id)
    let screen = windowSizePoints()
    func orNull(_ value: Any?) -> Any { value ?? NSNull() }
    switch name {
    case "value", "wdValue": return .value(orNull(node.value))
    case "label", "wdLabel": return .value(orNull(node.label))
    case "name", "wdName": return .value(orNull(node.name))
    case "type", "wdType": return .value(node.type)
    case "rawIdentifier", "identifier": return .value(orNull(node.identifier))
    case "placeholderValue", "wdPlaceholderValue": return .value(orNull(node.placeholder))
    case "enabled", "wdEnabled", "isEnabled": return .value(orNull(node.isEnabled))
    case "visible", "wdVisible", "isVisible", "displayed", "hittable", "isHittable":
      return .value(node.isVisible(screen: screen))
    case "accessible", "wdAccessible", "isAccessible": return .value(true)
    case "focused", "hasFocus", "wdFocused", "isFocused": return .value(orNull(node.focusedState))
    case "selected", "wdSelected", "isSelected": return .value(orNull(node.isSelected))
    case "rect", "wdRect", "frame": return .value(rectValue(node.rect))
    default: return .value(orNull(node.predicateObject(screen: screen)[name]))
    }
  }

  // MARK: - Element actions

  /// Taps through synthesis; uses XCUICoordinate only on pre-dispatch capability absence.
  func tapPoint(_ point: CGPoint) throws {
    let screen = windowSizePoints()
    guard screen.width <= 0 || TapBounds.onScreen(point, screen) else {
      throw RunnerError.invalidArgument(
        "tap point (\(Int(point.x)), \(Int(point.y))) is outside the \(Int(screen.width))x\(Int(screen.height)) screen; nothing was tapped")
    }
    _ = try gesture("tap", synthesized: { IPURBridge.synthesizeTap(at: point, pid: 0) }) { app in
      coordinate(app, point).tap()
    }
  }

  private func checkedTapElement(_ id: String, _ request: HTTPRequest) throws -> HTTPResponse {
    let point: CGPoint
    do {
      let plan = try CheckedElementTap(request.jsonObject())
      let screen = windowSizePoints()
      let node = try actionNode(id)
      guard node.axElement != nil else {
        throw RunnerError(status: 409, code: "target changed", message: "live target unavailable; no tap sent")
      }
      try plan.checkTarget(node.attributes)
      point = try plan.point(live: node.rect, screen: screen)
    } catch {
      var response = HTTPResponse.from(error)
      response.headers["X-IPU-Tap-Phase"] = "not_sent"
      return response
    }
    // No internal scroll or alternate implementation after the event boundary.
    do { try tapPoint(point) }
    catch { throw RunnerError.failed("checked tap outcome unknown after dispatch; no automatic retry") }
    return .value(NSNull())
  }

  private func clickElement(_ id: String) throws -> HTTPResponse {
    var node = try actionNode(id)
    guard node.rect.width > 0, node.rect.height > 0 else {
      throw RunnerError.failed("element \(id) has an empty frame and cannot be clicked")
    }
    let screen = windowSizePoints()
    var revealAttempted = false
    do {
      if screen.width > 0, !TapBounds.onScreen(node.center, screen) {
        // From here even a later stale-element read can follow delivered input.
        // A 404 must remain proof of no dispatch only before this boundary.
        revealAttempted = true
        try? scrollIntoView(id)
        node = try actionNode(id)
        guard TapBounds.onScreen(node.center, screen) else {
          throw RunnerError.invalidArgument("element remains off screen after reveal")
        }
      }
      try tapPoint(node.center)
      return .value(NSNull())
    } catch {
      if revealAttempted {
        throw RunnerError.failed("click outcome unknown after reveal; no automatic retry")
      }
      throw error
    }
  }

  /// Makes `id` the keyboard target: taps it unless it already has focus, then waits briefly for
  /// focus to land. `focused` is false when the element never reported focus (web views often
  /// don't): callers then need a keyboard on screen and a value readback before claiming success.
  private func focus(_ id: String) throws -> (node: UINode, focused: Bool) {
    var node = try actionNode(id, editing: true)
    if node.isFocused { return (node, true) }
    try tapPoint(node.center)
    let deadline = Date().addingTimeInterval(1.0)
    while Date() < deadline {
      RunLoop.current.run(until: Date().addingTimeInterval(0.1))
      if let fresh = try? freshNode(id) {
        node = fresh
        if fresh.isFocused { return (node, true) }
      }
    }
    return (node, false)
  }

  /// Whether a keyboard is on screen and which element, if any, holds focus. The trees come first
  /// (cheap); XCTest's keyboard query is the fallback because the keyboard can be hosted outside
  /// the app's tree (hardware, iOS 27: Settings' search showed a keyboard no tree held).
  private func keyboardState() -> (shown: Bool, focusedElsewhere: Bool) {
    var focusedElsewhere = false
    if let root = try? foregroundTree() {
      let nodes = root.descendants()
      focusedElsewhere = nodes.contains { $0.isFocused && $0.type != "XCUIElementTypeApplication" }
      if nodes.contains(where: { $0.type == "XCUIElementTypeKeyboard" }) { return (true, focusedElsewhere) }
      if springBoardTreeIfRelevant(foregroundPID: root.pid)?
        .descendants().contains(where: { $0.type == "XCUIElementTypeKeyboard" }) == true {
        return (true, focusedElsewhere)
      }
    }
    let application = foreground().application
    var shown = false
    IPURBridge.performWithoutQuiescence(application) {
      _ = IPURBridge.catchException { shown = application.keyboards.firstMatch.exists }
    }
    return (shown, focusedElsewhere)
  }

  /// Focus for typing: refuses (nothing typed) when the element did not take focus and either no
  /// keyboard is up or another element holds focus — the text would land elsewhere, or nowhere.
  /// A keyboard with no focused element anywhere is allowed (web views often report no focus);
  /// the caller then proves the text landed by reading the value back.
  private func focusForTyping(_ id: String) throws -> (node: UINode, focused: Bool) {
    let result = try focus(id)
    if result.focused { return result }
    let keyboard = keyboardState()
    if !keyboard.shown {
      throw RunnerError.failed("element \(id) did not take keyboard focus and no keyboard is shown; nothing was typed")
    }
    if keyboard.focusedElsewhere {
      throw RunnerError.failed("element \(id) did not take keyboard focus; another element holds it; nothing was typed")
    }
    return result
  }

  /// Types text (with WebDriver private-use key codes mapped) into whatever has focus.
  func typeIntoFocus(_ text: String, frequency: UInt = 60, mapKeys: Bool = true, targetPID: Int32? = nil) throws -> String {
    let mapped = mapKeys ? Self.mapWebDriverKeys(text) : text
    if mapped.isEmpty { return "none" }
    // Select before dispatch. An error may follow delivery of a prefix, so never
    // infer permission to replay or select a newly focused app after dispatch.
    if !IPURBridge.textSynthesisAvailable() {
      if targetPID != nil {
        throw RunnerError.invalidArgument("guarded text synthesis unavailable; nothing was sent")
      }
      let application = foreground().application
      let issuesBefore = recordedIssues.count
      var exception: String?
      IPURBridge.performWithoutQuiescence(application) {
        exception = IPURBridge.catchException { application.typeText(mapped) }
      }
      if let failure = exception ?? (recordedIssues.count > issuesBefore ? recordedIssues.last : nil) {
        throw RunnerError.failed("typing outcome unknown (XCUIApplication.typeText: \(failure)); do not retry input")
      }
      return "xcui-typetext"
    }
    if let error = IPURBridge.synthesizeText(mapped, charactersPerSecond: frequency, pid: targetPID ?? 0) {
      throw RunnerError.failed("typing outcome unknown (synthesis: \(error)); do not retry input")
    }
    return "synthesized"
  }

  /// WebDriver encodes special keys as private-use code points (U+E000…); XCTest typing wants
  /// XCUIKeyboardKey strings. Unknown private-use keys are dropped rather than typed literally.
  static func mapWebDriverKeys(_ text: String) -> String {
    var out = ""
    for scalar in text.unicodeScalars {
      switch scalar.value {
      case 0xE003: out += XCUIKeyboardKey.delete.rawValue
      case 0xE004: out += XCUIKeyboardKey.tab.rawValue
      case 0xE006, 0xE007: out += XCUIKeyboardKey.return.rawValue
      case 0xE00C: out += XCUIKeyboardKey.escape.rawValue
      case 0xE00D: out += " "
      case 0xE012: out += XCUIKeyboardKey.leftArrow.rawValue
      case 0xE013: out += XCUIKeyboardKey.upArrow.rawValue
      case 0xE014: out += XCUIKeyboardKey.rightArrow.rawValue
      case 0xE015: out += XCUIKeyboardKey.downArrow.rawValue
      case 0xE017: out += XCUIKeyboardKey.forwardDelete.rawValue
      case 0xE000...0xF8FF: continue
      default: out.unicodeScalars.append(scalar)
      }
    }
    return out
  }

  /// Joins runner's `value` (array of strings/characters, or a string) and `text` body forms.
  private func textArgument(_ body: [String: Any], preferText: Bool) -> String? {
    if preferText, let text = body["text"] as? String { return text }
    if let array = body["value"] as? [Any] { return array.map { "\($0)" }.joined() }
    if let string = body["value"] as? String { return string }
    return body["text"] as? String
  }

  private func setElementValue(_ id: String, _ request: HTTPRequest) throws -> HTTPResponse {
    let body = try request.jsonObject()
    let node = try freshNode(id)
    // Like runner: a bare `value` on a picker wheel or slider adjusts it; `text` always types.
    if body["text"] == nil, let value = textArgument(body, preferText: false) {
      if node.type == "XCUIElementTypePickerWheel" {
        try adjust(node, id) { $0.adjust(toPickerWheelValue: value) }
        return .value(NSNull())
      }
      if node.type == "XCUIElementTypeSlider" {
        guard let position = Double(value), (0...1).contains(position) else {
          throw RunnerError.invalidArgument("slider value must be a number in 0...1, got '\(value)'")
        }
        try adjust(node, id) { $0.adjust(toNormalizedSliderPosition: CGFloat(position)) }
        return .value(NSNull())
      }
    }
    guard let text = textArgument(body, preferText: true) else {
      throw RunnerError.invalidArgument("'value' or 'text' is required")
    }
    let (before, focused) = try focusForTyping(id)
    let keyboard = text.isEmpty ? KeyboardSettle.Verdict.absent : waitForKeyboard()
    if keyboard == .wait {
      throw Self.keyboardNotReady
    }
    let path = try typeIntoFocus(text, frequency: UInt((body["frequency"] as? NSNumber)?.intValue ?? 60))
    // An element that never reported focus (a web field) must show the text afterwards; otherwise
    // the keystrokes went to some other field and success would be a lie.
    if !focused, !text.isEmpty, let after = try? freshNode(id), (after.value ?? "") == (before.value ?? "") {
      throw RunnerError.failed(
        "typed into the focused field, but element \(id) did not report focus and its value did not change; the text may have gone to another field")
    }
    return .value(NSNull(), headers: ["X-IPU-Gesture": path, "X-IPU-Keyboard": keyboard.rawValue])
  }

  /// The keyboard frame as the trees show it (the app's, then SpringBoard's), else XCTest's query.
  private func keyboardFrame() -> CGRect? {
    if let root = try? foregroundTree() {
      if let node = root.descendants().first(where: { $0.type == "XCUIElementTypeKeyboard" }) { return node.rect }
      if let node = springBoardTreeIfRelevant(foregroundPID: root.pid)?
        .descendants().first(where: { $0.type == "XCUIElementTypeKeyboard" }) {
        return node.rect
      }
    }
    let application = foreground().application
    var frame: CGRect?
    IPURBridge.performWithoutQuiescence(application) {
      _ = IPURBridge.catchException {
        let keyboard = application.keyboards.firstMatch
        if keyboard.exists { frame = keyboard.frame }
      }
    }
    return frame
  }

  /// Waits, before any key is sent, for an arriving keyboard to settle (see `KeyboardSettle`).
  /// Returns `.wait` when it never did within `timeout`; nothing has been typed then.
  func waitForKeyboard(timeout: TimeInterval = 2.5) -> KeyboardSettle.Verdict {
    var settle = KeyboardSettle()
    let start = Date()
    while true {
      let frame = keyboardFrame()
      let elapsed = Date().timeIntervalSince(start)
      let verdict = settle.observe(frame, elapsed: elapsed)
      if verdict != .wait { return verdict }
      if elapsed >= timeout { return .wait }
      RunLoop.current.run(until: Date().addingTimeInterval(0.08))
    }
  }

  private func clearElement(_ id: String, _ request: HTTPRequest) throws -> HTTPResponse {
    let body = try request.jsonObject()
    if body["inputTarget"] != nil {
      guard let token = body["inputTarget"] as? String, token == id else {
        throw RunnerError.invalidArgument("input_target_mismatch; nothing was sent")
      }
      return try clearBoundInput(token)
    }
    var node = try focusForTyping(id).node
    var remaining = Self.clearableCount(node)
    // Deletes sent while the keyboard slides in are dropped like any other key.
    if remaining > 0, waitForKeyboard() == .wait { throw Self.keyboardNotReady }
    for _ in 0..<3 where remaining > 0 {
      _ = try typeIntoFocus(String(repeating: XCUIKeyboardKey.delete.rawValue, count: min(remaining, 500)), frequency: 120)
      guard let fresh = try? freshNode(id) else { break }
      node = fresh
      remaining = Self.clearableCount(node)
    }
    if remaining > 0 {
      throw RunnerError.failed("could not clear element \(id): \(remaining) characters remain")
    }
    return .value(NSNull())
  }

  private func boundClearState(_ token: String) throws -> (node: UINode, count: Int) {
    _ = try checkedInputTarget(token)
    let value = try fullElementValue(token, limit: 32768)
    guard value["complete"] as? Bool == true, let text = value["value"] as? String else {
      throw RunnerError.invalidArgument("bound clear value unavailable; nothing was sent")
    }
    return (try checkedInputTarget(token), text.count)
  }

  private func clearBoundInput(_ token: String) throws -> HTTPResponse {
    var started = false
    do {
      var state = try boundClearState(token)
      if state.count > 0 {
        let node = try checkedInputTarget(token)
        guard let ax = node.axElement else { throw RunnerError.failed("bound clear AX unavailable") }
        var readError: NSString?
        if let keys = IPURBridge.shortClearKeys(for: ax, error: &readError) {
          _ = try checkedInputTarget(token)
          started = !keys.isEmpty
          if !keys.isEmpty { _ = try typeIntoFocus(keys, frequency: 120, targetPID: node.pid) }
        } else {
          guard IPURBridge.textSelection(for: ax, error: &readError)?["can_select"]?.boolValue == true else {
            throw RunnerError.invalidArgument("targeted selection unavailable; nothing was sent")
          }
          _ = try checkedInputTarget(token)
          started = true
          guard let selected = IPURBridge.selectAllText(for: ax, pid: node.pid, retryState: nil, error: &readError),
                (selected["confirmed"] as? NSNumber)?.boolValue == true,
                let length = selected["utf16_length"] as? NSNumber else {
            throw RunnerError.failed("select-all not confirmed; no deletion was dispatched")
          }
          _ = try checkedInputTarget(token)
          guard let range = IPURBridge.textSelection(for: ax, error: &readError),
                range["location"]?.intValue == 0, range["length"]?.intValue == length.intValue,
                range["utf16_length"]?.intValue == length.intValue else {
            throw RunnerError.failed("selection changed before deletion; no deletion was dispatched")
          }
          if length.intValue > 0 {
            _ = try typeIntoFocus(XCUIKeyboardKey.delete.rawValue, frequency: 120, targetPID: node.pid)
          }
        }
        // AX publication can lag the acknowledgement; observe only, never replay deletion.
        let until = ProcessInfo.processInfo.systemUptime + 0.75
        repeat {
          state = try boundClearState(token)
          if state.count == 0 { break }
          RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.02))
        } while ProcessInfo.processInfo.systemUptime < until
      }
      guard state.count == 0 else { throw RunnerError.failed("bound clear incomplete") }
      elements.renew(token, node: state.node)
      return .value(NSNull())
    } catch {
      if started {
        inputBinding = nil
        throw RunnerError.failed("bound clear interrupted; deletion outcome unknown; inspect the original field")
      }
      throw RunnerError.invalidArgument("bound clear unavailable; nothing was sent")
    }
  }

  /// Characters still in a field (its placeholder shown as its value counts as empty).
  static func clearableCount(_ node: UINode) -> Int {
    let current = node.value ?? ""
    return current == node.placeholder ? 0 : current.count
  }

  /// Resolves a registered node to an XCUIElement (for the few XCUI-only APIs: picker/slider
  /// adjustment, force press). Matches by type, identity and frame; XCUI queries are slow, so this
  /// is used only where synthesis cannot stand in.
  func xcuiElement(for node: UINode) throws -> XCUIElement {
    let application = IPURBridge.application(forPID: node.pid)
      ?? XCUIApplication(bundleIdentifier: IPURBridge.bundleID(forPID: node.pid) ?? Self.springBoardBundleID)
    let type = XCUIElement.ElementType(rawValue: UInt(RunnerElementTypes.rawValue(of: node.type))) ?? .any
    var query = application.descendants(matching: type)
    if let identifier = node.identifier {
      query = query.matching(identifier: identifier)
    } else if let label = node.label {
      query = query.matching(NSPredicate(format: "label == %@", label))
    }
    var found: XCUIElement?
    let target = node.rect
    let exception = IPURBridge.catchException {
      let candidates = query.allElementsBoundByIndex
      if candidates.count == 1 {
        found = candidates[0]
        return
      }
      found = candidates.min { a, b in
        Self.frameDistance(a.frame, target) < Self.frameDistance(b.frame, target)
      }
    }
    if let exception { throw RunnerError.failed("XCUI element lookup failed: \(exception)") }
    guard let found else { throw RunnerError.notFound("no XCUI element matches \(node.type) at \(target)") }
    return found
  }

  private static func frameDistance(_ a: CGRect, _ b: CGRect) -> CGFloat {
    abs(a.minX - b.minX) + abs(a.minY - b.minY) + abs(a.width - b.width) + abs(a.height - b.height)
  }

  private func adjust(_ node: UINode, _ id: String, _ body: (XCUIElement) -> Void) throws {
    let current = try actionNode(id)
    let element = try xcuiElement(for: current)
    let application = IPURBridge.application(forPID: node.pid)
    let issuesBefore = recordedIssues.count
    var exception: String?
    IPURBridge.performWithoutQuiescence(application) {
      exception = IPURBridge.catchException { body(element) }
    }
    if let failure = exception ?? (recordedIssues.count > issuesBefore ? recordedIssues.last : nil) {
      throw RunnerError.failed("adjusting element \(id) failed: \(failure)")
    }
  }

  // MARK: - Element gestures (/wda/element/:id/:action)

  private func touch(_ steps: [(String, CGPoint, Double)]) -> [[String: Any]] {
    steps.map { ["type": $0.0, "x": $0.1.x, "y": $0.1.y, "t": $0.2] }
  }

  private func synthesizePaths(_ paths: [[[String: Any]]], name: String) throws {
    if let error = timed("Synthesize", { IPURBridge.synthesizeTouchPaths(paths, name: name) }) {
      throw RunnerError.failed("\(name) failed: \(error)")
    }
  }

  private func elementGesture(_ id: String, _ action: String, _ request: HTTPRequest) throws -> HTTPResponse {
    let body = try request.jsonObject()
    if action == "scrollTo" { return try revealElement(id) }
    let node = try actionNode(id)
    let frame = node.rect
    let center = node.center
    switch action {
    case "touchAndHold":
      let duration = max(0.05, number(body, "duration") ?? 1.0)
      if let error = IPURBridge.synthesizeLongPress(at: center, duration: duration, pid: 0) {
        throw RunnerError.failed("touchAndHold failed: \(error)")
      }
    case "tap":
      try tapPoint(center)
    case "doubleTap":
      try synthesizePaths([
        touch([("down", center, 0), ("up", center, 0.05)]),
        touch([("down", center, 0.15), ("up", center, 0.2)]),
      ], name: "ipu-double-tap")
    case "twoFingerTap":
      let offset = min(20, max(4, frame.width / 6))
      let left = CGPoint(x: center.x - offset, y: center.y)
      let right = CGPoint(x: center.x + offset, y: center.y)
      try synthesizePaths([
        touch([("down", left, 0), ("up", left, 0.1)]),
        touch([("down", right, 0), ("up", right, 0.1)]),
      ], name: "ipu-two-finger-tap")
    case "pinch":
      let scale = number(body, "scale") ?? 1
      let velocity = abs(number(body, "velocity") ?? 1)
      guard scale > 0 else { throw RunnerError.invalidArgument("'scale' must be positive") }
      let half = max(10, min(frame.width, frame.height) / 2 * 0.9)
      let start = scale >= 1 ? half / max(scale, 1) * 0.5 : half
      let end = scale >= 1 ? min(half, start * scale) : max(5, half * scale)
      let duration = min(3, max(0.25, abs(scale - 1) / max(0.1, velocity)))
      try synthesizePaths(twoFingerPaths(center: center, duration: duration) { t in
        let radius = start + (end - start) * t
        return (CGPoint(x: center.x - radius, y: center.y), CGPoint(x: center.x + radius, y: center.y))
      }, name: "ipu-pinch")
    case "rotate":
      let rotation = number(body, "rotation") ?? 0
      let velocity = abs(number(body, "velocity") ?? 1)
      let radius = max(10, min(frame.width, frame.height) / 4)
      let duration = min(3, max(0.25, abs(rotation) / max(0.1, velocity)))
      try synthesizePaths(twoFingerPaths(center: center, duration: duration) { t in
        let angle = rotation * t
        let dx = radius * cos(angle), dy = radius * sin(angle)
        return (CGPoint(x: center.x - dx, y: center.y - dy), CGPoint(x: center.x + dx, y: center.y + dy))
      }, name: "ipu-rotate")
    case "forceTouch":
      guard XCUIDevice.shared.responds(to: NSSelectorFromString("supportsPressureInteraction")),
            (XCUIDevice.shared.value(forKey: "supportsPressureInteraction") as? Bool) == true
      else {
        // runner's exact refusal, which RunnerClient maps to ForcePressUnsupported.
        throw RunnerError(status: 400, code: "invalid argument", message: "Force press is not supported on this device")
      }
      let element = try xcuiElement(for: node)
      let coordinate = element.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5))
      if let exception = IPURBridge.catchException({ _ = coordinate.perform(NSSelectorFromString("forcePress")) }) {
        throw RunnerError.failed("forceTouch failed: \(exception)")
      }
    case "swipe", "scroll":
      guard let direction = (body["direction"] as? String)?.lowercased() else {
        throw RunnerError.invalidArgument("'direction' is required for \(action)")
      }
      let reach = action == "swipe" ? 0.8 : min(1, max(0.1, number(body, "distance") ?? 0.5))
      let dx = frame.width / 2 * reach, dy = frame.height / 2 * reach
      // swipe "up" moves the finger up; scroll "up" reveals content above (finger moves down).
      let sign: CGFloat = action == "swipe" ? 1 : -1
      var end = center
      switch direction {
      case "up": end.y -= dy * sign
      case "down": end.y += dy * sign
      case "left": end.x -= dx * sign
      case "right": end.x += dx * sign
      default: throw RunnerError.invalidArgument("unknown direction '\(direction)'")
      }
      let duration = action == "swipe" ? 0.15 : 0.5
      if let error = IPURBridge.synthesizeDrag(from: center, to: end, duration: duration, pid: 0) {
        throw RunnerError.failed("\(action) failed: \(error)")
      }
    default:
      throw RunnerError(status: 404, code: "unknown command", message: "wda/element/:id/\(action) is not supported by the native runner")
    }
    return .value(NSNull())
  }

  private func twoFingerPaths(
    center: CGPoint, duration: Double, at position: (CGFloat) -> (CGPoint, CGPoint)
  ) -> [[[String: Any]]] {
    let steps = max(4, min(60, Int(duration / 0.016)))
    var first: [(String, CGPoint, Double)] = []
    var second: [(String, CGPoint, Double)] = []
    for step in 0...steps {
      let t = CGFloat(step) / CGFloat(steps)
      let (a, b) = position(t)
      let kind = step == 0 ? "down" : "move"
      first.append((kind, a, duration * Double(t)))
      second.append((kind, b, duration * Double(t)))
    }
    let (a, b) = position(1)
    first.append(("up", a, duration))
    second.append(("up", b, duration))
    return [touch(first), touch(second)]
  }

  /// Approximates runner's scrollTo: drags the screen toward the element until its frame sits inside
  /// the visible band, re-reading the element after each drag.
  private func revealElement(_ id: String) throws -> HTTPResponse {
    // Revealing a disabled/offscreen/unlaid-out row does not activate it, and
    // cannot require a visible, stable target frame before scrolling begins.
    _ = try liveElement(id)
    try scrollIntoView(id)
    return .value(NSNull())
  }

  private func scrollIntoView(_ id: String) throws {
    let screen = windowSizePoints()
    let band = CGRect(x: 0, y: screen.height * 0.12, width: screen.width, height: screen.height * 0.73)
    for _ in 0..<12 {
      let node = try freshNode(id)
      let frame = node.rect
      if frame.width > 0, frame.height > 0, band.contains(CGPoint(x: frame.midX, y: frame.midY)) { return }
      let x = screen.width / 2
      var start = CGPoint(x: x, y: screen.height * 0.65)
      var end = CGPoint(x: x, y: screen.height * 0.35)
      if frame.midY < band.minY && frame.height > 0 {
        swap(&start, &end)
      } else if frame.midX > screen.width {
        start = CGPoint(x: screen.width * 0.8, y: screen.height / 2)
        end = CGPoint(x: screen.width * 0.2, y: screen.height / 2)
      } else if frame.maxX < 0 {
        start = CGPoint(x: screen.width * 0.2, y: screen.height / 2)
        end = CGPoint(x: screen.width * 0.8, y: screen.height / 2)
      }
      // Most of the way fast, the last stretch slow: the release speed is what the list keeps
      // gliding with, and resting the finger before lifting does not reset it (hardware, iPhone
      // 17 Pro Max: a 200 ms rest still glided ~130 pt). With a slow tail the list stops where
      // the drag ended, so the element's frame is final at once and a tap right after lands — a
      // tap during a glide only stops the glide.
      let paths = try W3CActions.pointerPaths(ScrollDrag.actions(from: start, to: end)) { _ in .zero }
      if let error = timed("Synthesize", { IPURBridge.synthesizeTouchPaths(paths, name: "ipu-scroll-to") }) {
        throw RunnerError.failed("scrollTo failed: \(error)")
      }
    }
    throw RunnerError.failed("could not scroll element \(id) into view")
  }

  private func pickerWheelSelect(_ id: String, _ request: HTTPRequest) throws -> HTTPResponse {
    let body = try request.jsonObject()
    let order = (body["order"] as? String ?? "next").lowercased()
    let offset = number(body, "offset") ?? 0.2
    guard order == "next" || order == "previous" else {
      throw RunnerError.invalidArgument("'order' must be 'next' or 'previous'")
    }
    let node = try actionNode(id)
    guard node.type == "XCUIElementTypePickerWheel" else {
      throw RunnerError.invalidArgument("element \(id) is \(node.type), not a picker wheel")
    }
    let before = node.value
    let frame = node.rect
    let dy = frame.height * CGFloat(offset) * (order == "next" ? 1 : -1)
    try tapPoint(CGPoint(x: frame.midX, y: frame.midY + dy))
    // runner reports an error when the wheel did not move; poll the value briefly.
    let deadline = Date().addingTimeInterval(1.5)
    while Date() < deadline {
      RunLoop.current.run(until: Date().addingTimeInterval(0.1))
      if let fresh = try? freshNode(id), fresh.value != before { return .value(NSNull()) }
    }
    throw RunnerError.failed("picker wheel value did not change from '\(before ?? "")' after selecting \(order)")
  }

  // MARK: - W3C actions

  private func performActions(_ request: HTTPRequest) throws -> HTTPResponse {
    let body = try request.jsonObject()
    guard let sources = body["actions"] as? [[String: Any]] else {
      throw RunnerError.invalidArgument("'actions' must be an array of input sources")
    }
    var paths: [[[String: Any]]] = []
    var keys = ""
    for source in sources {
      let actions = source["actions"] as? [[String: Any]] ?? []
      switch source["type"] as? String {
      case "pointer":
        paths += try W3CActions.pointerPaths(actions) { try self.actionNode($0).center }
      case "key":
        for action in actions where action["type"] as? String == "keyDown" {
          keys += action["value"] as? String ?? ""
        }
      case "none", nil:
        continue
      case let other?:
        throw RunnerError.invalidArgument("unsupported input source type '\(other)'")
      }
    }
    var used: [String] = []
    let screen = windowSizePoints()
    if screen.width > 0, let off = TapBounds.firstOffScreen(paths, screen) {
      throw RunnerError.invalidArgument(
        "action point (\(Int(off.x)), \(Int(off.y))) is outside the \(Int(screen.width))x\(Int(screen.height)) screen; nothing was sent")
    }
    if !paths.isEmpty {
      if let point = W3CActions.coordinateTapPoint(paths) {
        let response = try gesture("actions tap", synthesized: {
          IPURBridge.synthesizeTouchPaths(paths, name: "ipu-w3c-actions")
        }) { app in coordinate(app, point).tap() }
        used.append(response.headers["X-IPU-Gesture"] ?? "unknown")
      } else {
        let backend = try GestureDelivery.run("actions", synthesisAvailable: IPURBridge.eventSynthesisAvailable(), synthesized: {
          timed("Synthesize", { IPURBridge.synthesizeTouchPaths(paths, name: "ipu-w3c-actions") })
        }, fallback: {
          throw RunnerError.invalidArgument("actions require event synthesis, which is unavailable; nothing was sent")
        })
        used.append(backend)
      }
    }
    if !keys.isEmpty {
      used.append(try typeIntoFocus(keys))
    }
    return .value(NSNull(), headers: ["X-IPU-Gesture": used.joined(separator: ",")])
  }

  // MARK: - Device and apps

  /// 处理 runner 按键请求；Home 复用桌面激活逻辑，其余按键沿用设备事件。
  private func pressButton(_ request: HTTPRequest) throws -> HTTPResponse {
    let body = try request.jsonObject()
    let name = (body["name"] as? String ?? "").lowercased()
    let button: XCUIDevice.Button
    switch name {
    case "home": return try home()
    #if targetEnvironment(simulator)
    // The Simulator has no volume buttons (the API is unavailable there).
    case "volumeup", "volumedown":
      throw RunnerError.invalidArgument("the Simulator has no volume buttons; only home is supported")
    #else
    case "volumeup": button = .volumeUp
    case "volumedown": button = .volumeDown
    #endif
    default: throw RunnerError.invalidArgument("unsupported button '\(name)'; use home, volumeUp or volumeDown")
    }
    defer { IPURBridge.invalidateRequestCache() }
    let issuesBefore = recordedIssues.count
    if let exception = IPURBridge.catchException({ XCUIDevice.shared.press(button) }) {
      throw RunnerError.failed("pressButton \(name) failed: \(exception)")
    }
    if recordedIssues.count > issuesBefore {
      throw RunnerError.failed("pressButton \(name) failed: \(recordedIssues.last ?? "unknown issue")")
    }
    return .value(NSNull())
  }

  private func activate(_ bundle: String) throws -> Int32 {
    let application = XCUIApplication(bundleIdentifier: bundle)
    let issuesBefore = recordedIssues.count
    var exception: String?
    IPURBridge.performWithoutQuiescence(application) {
      exception = IPURBridge.catchException { application.activate() }
      IPURBridge.invalidateRequestCache()
    }
    if let failure = exception ?? (recordedIssues.count > issuesBefore ? recordedIssues.last : nil) {
      throw RunnerError.failed("launching \(bundle) failed: \(failure)")
    }
    return IPURBridge.pid(for: application)
  }

  /// runner's `apps/terminate`: quit the app, so the next launch starts on its first screen instead
  /// of the page it was left on. Answers whether it was running.
  private func terminateApp(_ request: HTTPRequest) throws -> HTTPResponse {
    let body = try request.jsonObject()
    let bundle = try requiredString(body, "bundleId", "bundle")
    let application = XCUIApplication(bundleIdentifier: bundle)
    let wasRunning = application.state != .notRunning && application.state != .unknown
    if wasRunning {
      let issuesBefore = recordedIssues.count
      var exception: String?
      IPURBridge.performWithoutQuiescence(application) {
        exception = IPURBridge.catchException { application.terminate() }
        IPURBridge.invalidateRequestCache()
      }
      if let failure = exception ?? (recordedIssues.count > issuesBefore ? recordedIssues.last : nil) {
        throw RunnerError.failed("terminate \(bundle) failed: \(failure)")
      }
    }
    return .value(wasRunning)
  }

  private func launchApp(_ request: HTTPRequest) throws -> HTTPResponse {
    let body = try request.jsonObject()
    let bundle = try requiredString(body, "bundleId", "bundle")
    _ = try activate(bundle)
    return .value(NSNull())
  }

  /// Active apps as runner lists them, the foreground app first (RunnerClient reads the first entry as
  /// the frontmost bundle, and "only SpringBoard" as the Home Screen).
  private func appsList() -> HTTPResponse {
    let target = foreground()
    var pids = IPURBridge.activeApplicationPIDs().map(\.int32Value)
    if target.pid > 0 {
      pids.removeAll { $0 == target.pid }
      pids.insert(target.pid, at: 0)
    }
    let apps: [[String: Any]] = pids.map { pid in
      ["pid": Int(pid), "bundleId": IPURBridge.bundleID(forPID: pid).map { $0 as Any } ?? NSNull()]
    }
    return .value(apps)
  }

  private func activeAppInfo() -> HTTPResponse {
    let target = foreground()
    return .value([
      "pid": Int(target.pid),
      "bundleId": target.bundleID.map { $0 as Any } ?? NSNull(),
      "name": "",
      "processArguments": ["args": [], "env": [:]],
    ])
  }

  /// Mini programs sometimes mount a native editor over a persistent
  /// web field. Only a live pair proven *before* leaving the app can be
  /// restored. Matching just a point or a placeholder is insufficient.
  private func pastePair(_ original: UINode, anchor: UINode? = nil) -> (UINode, UINode?)? {
    guard let prompt = original.placeholder, !prompt.isEmpty else { return nil }
    IPURBridge.invalidateRequestCache()
    guard let root = try? foregroundTree(), root.treeComplete, root.pid == original.pid else { return nil }
    let rows = root.descendants()
    let focused = rows.filter { $0.isFocused && ["XCUIElementTypeTextField", "XCUIElementTypeTextView",
      "XCUIElementTypeSearchField", "XCUIElementTypeSecureTextField"].contains($0.type) }
    let candidates = rows.filter { row in
      row.type == original.type && row.placeholder == prompt && row.isEnabled == true
        && row.isVisible(screen: windowSizePoints()) && row.axElement != nil
        && abs(row.rect.minX - original.rect.minX) < 2 && abs(row.rect.minY - original.rect.minY) < 2
        && abs(row.rect.maxX - original.rect.maxX) < 2 && abs(row.rect.maxY - original.rect.maxY) < 2
    }
    let anchors = candidates.filter { !$0.isFocused && $0.value == prompt }
    guard anchors.count == 1, let base = anchors.first, let baseAX = base.axElement else { return nil }
    if let anchor {
      guard let old = anchor.axElement, IPURBridge.sameAXElement(baseAX, old),
            base.rect == anchor.rect, base.identifier == anchor.identifier, base.label == anchor.label else { return nil }
    }
    if focused.isEmpty && candidates.count == 1 && anchor != nil { return (base, nil) }
    guard focused.count == 1, let editor = focused.first, candidates.count == 2,
          candidates.contains(where: { $0 === editor }), let editorAX = editor.axElement,
          let originalAX = original.axElement,
          IPURBridge.pid(forAXElement: editorAX) == IPURBridge.pid(forAXElement: originalAX),
          !IPURBridge.sameAXElement(baseAX, editorAX),
          anchor != nil || IPURBridge.sameAXElement(editorAX, originalAX) else { return nil }
    return (base, editor)
  }

  private func restorePasteEditor(_ original: UINode, anchor: UINode) throws -> String {
    guard let (base, existing) = pastePair(original, anchor: anchor), let ax = base.axElement else {
      throw RunnerError.failed("original web field not proven; paste withheld")
    }
    if existing == nil {
      let error = IPURBridge.synthesizePasteFocusTap(ax, at: base.center, appPID: base.pid,
        ownerPID: IPURBridge.pid(forAXElement: ax), allowDispatch: {
          guard let (_, editor) = self.pastePair(original, anchor: anchor) else { return false }
          return editor == nil
        })
      if let error { throw RunnerError.failed("web field restore refused: \(error)") }
    }
    for _ in 0..<5 {
      RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.1))
      guard let (_, restored) = pastePair(original, anchor: anchor), let editor = restored else { continue }
      let token = elements.register(editor)
      inputBinding = token
      guard (try? checkedInputTarget(token)) != nil,
            Self.completeText(try? fullElementValue(token, limit: 32768)) == "" else { break }
      return token
    }
    throw RunnerError.failed("original web editor not restored empty; paste withheld")
  }

  /// One explicit clipboard replacement and one verified edit-menu action.
  /// Never retry a paste, press Return or accept an iOS permission dialog.
  private func pasteOnce(_ request: HTTPRequest) throws -> HTTPResponse {
    let body = try request.jsonObject()
    guard var token = body["inputTarget"] as? String, let text = body["text"] as? String,
          (1...1000).contains(text.unicodeScalars.count),
          !text.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) })
    else { throw RunnerError.invalidArgument("invalid paste request; nothing was sent") }
    let node = try checkedInputTarget(token)
    guard let before = Self.completeText(try? fullElementValue(token, limit: 32768)), before.isEmpty
    else { throw RunnerError.invalidArgument("paste requires a readable empty field; nothing was sent") }
    let current = try checkedInputTarget(token)
    guard current.pid == node.pid else {
      throw RunnerError.invalidArgument("paste target changed; nothing was sent")
    }
    // iOS rejects writes from a background test host (PBErrorDomain 10/11).
    // Switch only after proving the original, non-secure target. Refuse a changed field rather than selecting a different target.
    let front = foreground()
    guard front.pid == current.pid, let bundle = front.bundleID,
          let hostID = Bundle.main.bundleIdentifier, hostID.hasSuffix(".xctrunner"),
          hostID != bundle, bundle != Self.springBoardBundleID else {
      throw RunnerError.invalidArgument("paste needs a verified application; nothing was sent")
    }
    let anchor = pastePair(current)?.0
    let host = XCUIApplication(bundleIdentifier: hostID)
    let original = front.application
    func activate(_ app: XCUIApplication) -> Bool {
      var ok = false
      let failure = IPURBridge.catchException {
        IPURBridge.performWithoutQuiescence(app) { app.activate() }
        ok = app.state == .runningForeground
      }
      IPURBridge.invalidateRequestCache()
      return failure == nil && ok
    }
    guard activate(host) else { throw RunnerError.failed("paste host unavailable; check foreground") }
    let board = UIPasteboard.general
    let previous = board.changeCount
    board.setItems([["public.utf8-plain-text": text]],
                   options: [.localOnly: true, .expirationDate: Date(timeIntervalSinceNow: 30)])
    let generation = board.changeCount
    let written = generation != previous && board.string == text && board.changeCount == generation
    guard activate(original) else { throw RunnerError.failed("could not restore paste target; inspect screen") }
    guard written else { throw RunnerError.failed("clipboard write not confirmed; no paste key issued") }
    var restored = false
    for attempt in 0..<5 {
      if attempt > 0 { Thread.sleep(forTimeInterval: 0.1) }
      if let same = try? checkedInputTarget(token), same.pid == current.pid,
         Self.completeText(try? fullElementValue(token, limit: 32768)) == before {
        restored = true
        break
      }
    }
    if !restored {
      guard let anchor else { throw RunnerError.failed("focus or value changed; no paste issued") }
      token = try restorePasteEditor(current, anchor: anchor)
    }
    // A synthesized Command-V can be acknowledged without inserting
    // anything. Use only UIKit's Paste menu item, never an app button.
    guard let field = try? checkedInputTarget(token), let ax = field.axElement,
          field.pid == current.pid, field.isVisible(screen: windowSizePoints()) else {
      throw RunnerError.failed("original field unavailable after writing clipboard")
    }
    let point = field.center
    guard let owner = elements.owner(token), owner == IPURBridge.pid(forAXElement: ax) else {
      throw RunnerError.failed("paste field owner changed")
    }
    let tapError = IPURBridge.synthesizePasteFocusTap(ax, at: point, appPID: field.pid, ownerPID: owner,
      allowDispatch: {
        // The bridge just verified the point by hit-testing the exact AX
        // element. Recheck the binding and caret, not an unrelated scene.
        guard let live = try? self.checkedReplacementTarget(token, original: field, requireFocus: true),
              live.rect == field.rect, let liveAX = live.axElement,
              IPURBridge.sameAXElement(liveAX, ax) else { return false }
        return Self.completeText(try? self.fullElementValue(token, limit: 32768)) == before
      })
    if let tapError { throw RunnerError.failed("original edit menu unavailable after clipboard change: \(tapError)") }
    let labels = ["Paste", "粘贴", "貼上", "ペースト", "붙여넣기"]
    func menuItem() -> UINode? {
      IPURBridge.invalidateRequestCache()
      guard let root = try? foregroundTree(), root.pid == field.pid, root.treeComplete else { return nil }
      let items = root.descendants().filter { item in
        item.type == "XCUIElementTypeMenuItem" && item.isEnabled == true
          && item.isVisible(screen: windowSizePoints())
          && ([item] + item.descendants()).contains { labels.contains($0.label ?? "") }
      }
      return items.count == 1 ? items.first : nil
    }
    var item: UINode?
    for _ in 0..<3 {
      RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.14))
      if let visible = menuItem() { item = visible; break }
    }
    // Some hosted editors show the system edit menu in a separate window
    // which the app AX tree omits. XCTest can query the menu directly.
    func systemPasteItem() -> XCUIElement? {
      var result: XCUIElement?
      let failure = IPURBridge.catchException {
        IPURBridge.performWithoutQuiescence(original) {
          let matches = original.menuItems.matching(NSPredicate(format: "label IN %@", labels)).allElementsBoundByIndex
          if matches.count == 1, let match = matches.first, match.isEnabled, match.isHittable {
            result = match
          }
        }
      }
      return failure == nil ? result : nil
    }
    let native = item == nil ? systemPasteItem() : nil
    let nativeFrame = native?.frame
    guard let same = try? checkedInputTarget(token), same.pid == field.pid,
          Self.completeText(try? fullElementValue(token, limit: 32768)) == before
    else { throw RunnerError.failed("original field no longer focused and empty; paste withheld") }
    if let item, let originalItem = item.axElement,
       let confirmed = menuItem(), let menuAX = confirmed.axElement,
       IPURBridge.sameAXElement(originalItem, menuAX), confirmed.rect == item.rect {
      guard board.changeCount == generation else { throw RunnerError.failed("clipboard changed; paste withheld") }
      guard IPURBridge.synthesizeTap(at: confirmed.center, pid: field.pid) == nil else {
        throw RunnerError.failed("paste event unconfirmed; do not retry")
      }
    } else if let nativeFrame, let confirmed = systemPasteItem(), confirmed.frame == nativeFrame,
              abs(nativeFrame.midY - field.center.y) < 120, board.changeCount == generation {
      let failure = IPURBridge.catchException {
        IPURBridge.performWithoutQuiescence(original) { confirmed.tap() }
      }
      if failure != nil { throw RunnerError.failed("system paste event unconfirmed; do not retry") }
    } else {
      throw RunnerError.failed("no stable Paste menu for the original field; inspect screen")
    }
    for sample in 0..<5 {
      if sample > 0 { Thread.sleep(forTimeInterval: 0.1) }
      guard let after = try? checkedInputTarget(token, requireFocus: false), after.pid == current.pid
      else { break }
      if Self.completeText(try? fullElementValue(token, limit: 32768)) == before + text {
        return .value(["verified": true], headers: ["X-IPU-Gesture": "targeted-paste"])
      }
    }
    if let anchor, let baseAX = anchor.axElement {
      IPURBridge.invalidateRequestCache()
      if let root = try? foregroundTree(), root.pid == field.pid, root.treeComplete {
        let matches = root.descendants().filter { row in
          row.type == anchor.type && row.rect == anchor.rect && row.value == text
            && row.axElement.map { IPURBridge.sameAXElement(baseAX, $0) } == true
        }
        if matches.count == 1, let match = matches.first,
           Self.completeText(try? fullElementValue(elements.register(match), limit: 32768)) == text {
          return .value(["verified": true, "redrawn": true], headers: ["X-IPU-Gesture": "targeted-paste"])
        }
      }
    }
    // A reactive web page may replace its DOM node on the input event.
    // Only read a uniquely identified equivalent field. Never send more input.
    IPURBridge.invalidateRequestCache()
    if let root = try? foregroundTree(), root.pid == field.pid, root.treeComplete,
       field.identifier != nil || field.label != nil {
      let matches = root.descendants().filter {
        $0.type == field.type && $0.label == field.label && $0.identifier == field.identifier
          && $0.placeholder == field.placeholder && $0.isVisible(screen: windowSizePoints())
      }
      if matches.count == 1, let replacement = matches.first, let handle = replacement.axElement,
         IPURBridge.pid(forAXElement: handle) == owner, replacement.rect == field.rect,
         replacement.value == text,
         Self.completeText(try? fullElementValue(elements.register(replacement), limit: 32768)) == text {
        return .value(["verified": true, "redrawn": true], headers: ["X-IPU-Gesture": "targeted-paste"])
      }
    }
    throw RunnerError.failed("paste outcome unknown; inspect the original field and do not retry")
  }

  private func runnerKeys(_ request: HTTPRequest) throws -> HTTPResponse {
    let body = try request.jsonObject()
    guard let text = textArgument(body, preferText: false) else {
      throw RunnerError.invalidArgument("'value' must be an array of strings")
    }
    let frequency = UInt(max(1, (body["frequency"] as? NSNumber)?.intValue ?? 60))
    if body["inputTarget"] != nil {
      guard let token = body["inputTarget"] as? String, !token.isEmpty else {
        throw RunnerError.invalidArgument("invalid inputTarget; nothing was sent")
      }
      return try boundKeys(text, token: token, frequency: frequency)
    }
    let keyboard = text.isEmpty ? KeyboardSettle.Verdict.absent : waitForKeyboard()
    if keyboard == .wait {
      throw Self.keyboardNotReady
    }
    let path = try typeIntoFocus(text, frequency: frequency)
    return .value(NSNull(), headers: ["X-IPU-Gesture": path, "X-IPU-Keyboard": keyboard.rawValue])
  }

  private func dismissKeyboard(_ request: HTTPRequest) throws -> HTTPResponse {
    let body = (try? request.jsonObject()) ?? [:]
    let names = (body["keyNames"] as? [String]) ?? ["Done", "Return", "return", "Hide keyboard"]
    let root = try foregroundTree()
    var keyboard = root.descendants().first { $0.type == "XCUIElementTypeKeyboard" }
    if keyboard == nil, let springBoard = springBoardTreeIfRelevant(foregroundPID: root.pid) {
      keyboard = springBoard.descendants().first { $0.type == "XCUIElementTypeKeyboard" }
    }
    guard let keyboard else { return .value(NSNull()) }  // no keyboard: already dismissed
    let keys = keyboard.descendants().filter {
      ($0.type == "XCUIElementTypeButton" || $0.type == "XCUIElementTypeKey")
        && (names.contains($0.label ?? "\u{0}") || names.contains($0.name ?? "\u{0}"))
    }
    guard let key = keys.first(where: { $0.isVisible(screen: windowSizePoints()) }) ?? keys.first else {
      throw RunnerError.failed("Did not know how to dismiss the keyboard. Try to dismiss it in the way supported by your application under test.")
    }
    try tapPoint(key.center)
    return .value(NSNull())
  }

  private func openURL(_ request: HTTPRequest) throws -> HTTPResponse {
    let body = try request.jsonObject()
    guard let string = body["url"] as? String, let url = URL(string: string) else {
      throw RunnerError.invalidArgument("'url' must be a valid URL string")
    }
    if #available(iOS 16.4, *) {
      defer { IPURBridge.invalidateRequestCache() }
      if let exception = IPURBridge.catchException({ XCUIDevice.shared.system.open(url) }) {
        throw RunnerError.failed("opening \(string) failed: \(exception)")
      }
      return .value(NSNull())
    }
    // Before iOS 16.4: type the URL into Safari's address field.
    let safari = XCUIApplication(bundleIdentifier: "com.apple.mobilesafari")
    let issuesBefore = recordedIssues.count
    var exception: String?
    IPURBridge.performWithoutQuiescence(safari) {
      exception = IPURBridge.catchException {
        safari.activate()
        IPURBridge.invalidateRequestCache()
        let field = safari.textFields.firstMatch
        field.tap()
        safari.typeText(string + "\n")
      }
    }
    if let failure = exception ?? (recordedIssues.count > issuesBefore ? recordedIssues.last : nil) {
      throw RunnerError.failed("opening \(string) through Safari failed: \(failure)")
    }
    return .value(NSNull())
  }

  /// Lock state when SpringBoardServices is unavailable to the inline path: the cover sheet
  /// (lock screen) window present in SpringBoard's tree.
  /// nil when neither SpringBoardServices nor SpringBoard's tree can be read — never guess
  /// "unlocked" (that let wda/unlock report success on a phone it never saw).
  private func lockedOnMain() -> Bool? {
    var known = ObjCBool(false)
    let locked = IPURBridge.isScreenLocked(&known)
    if known.boolValue { return locked }
    guard let springBoard = IPURBridge.systemApplicationElement() else { return nil }
    let tree = IPURBridge.runnerTree(
      forAXElement: springBoard, maxDepth: 6, maxNodes: 500, extensionCallLimit: 0, rememberKey: nil)
    guard let root = tree[IPURTreeRootKey] as? [String: Any] else { return nil }
    let node = UINode(raw: root, parent: nil, pid: 0)
    return node.descendants().contains { $0.identifier == "SBCoverSheetWindow" && $0.rect.height > 0 }
  }

  private func lockScreen() throws -> HTTPResponse {
    if lockedOnMain() == true { return .value(NSNull()) }
    if let error = IPURBridge.pressLockButton() { throw RunnerError.failed(error) }
    return .value(NSNull())
  }

  private func unlockScreen() throws -> HTTPResponse {
    // With a passcode a Home press only shows the passcode pad (runner cannot type it either).
    switch lockedOnMain() {
    case false?: return .value(NSNull())
    case nil: throw RunnerError.failed("the lock state could not be read; nothing was pressed")
    case true?: break
    }
    // A set or unreadable passcode cannot be entered from here: fail closed without pressing
    // anything, so a dark phone is not lit up just to show its keypad.
    guard let passcodeEnabled = IPURBridge.screenLockStatus()?["passcodeEnabled"]?.boolValue else {
      throw RunnerError(status: 409, code: "unknown error",
                        message: "passcode_status_unknown: could not verify whether a passcode is set; nothing was pressed")
    }
    if passcodeEnabled {
      throw RunnerError(status: 409, code: "unknown error",
                        message: "passcode_required: a passcode is set on this iPhone, so it cannot be unlocked remotely; unlock it in hand")
    }
    defer { IPURBridge.invalidateRequestCache() }
    // Without a passcode a dark phone needs two presses: the first only wakes it to the lock
    // screen (iPhone 13, iOS 27), the second opens it. Stop as soon as it is open — one press
    // more would leave the app it was showing for the Home screen.
    for _ in 0..<3 {
      if let exception = IPURBridge.catchException({ XCUIDevice.shared.press(.home) }) {
        throw RunnerError.failed("unlock failed: \(exception)")
      }
      RunLoop.current.run(until: Date().addingTimeInterval(0.6))
      IPURBridge.invalidateRequestCache()
      if lockedOnMain() == false { return .value(NSNull()) }
    }
    throw RunnerError.failed("pressed Home three times but the phone is still locked")
  }

  // MARK: - On-device settle

  /// `GET /wda/settle?budget_ms=&quiet_ms=&min_ms=&tolerance_px=` — waits (on the phone) until
  /// the screen stopped changing for `quiet_ms`, comparing small grayscale captures, and reports
  /// `{stable, waited_ms, frames, changed_px, blank, capture_ms}`. The daemon then reads the tree
  /// once instead of shipping screenshots to the Mac and polling trees. `blank` flags a capture
  /// whose content band is one colour (an app hiding its screen): such frames prove nothing.
  func settleScreen(_ request: HTTPRequest) -> HTTPResponse {
    func query(_ key: String, _ fallback: Double, _ range: ClosedRange<Double>) -> Double {
      min(range.upperBound, max(range.lowerBound, request.query[key].flatMap(Double.init) ?? fallback))
    }
    let budget = query("budget_ms", 2000, 50...15000)
    let quiet = query("quiet_ms", 150, 0...3000)
    let minWait = query("min_ms", 0, 0...2000)
    let tolerance = Int(query("tolerance_px", 6, 0...100_000))
    let started = Date()
    func elapsedMs() -> Double { Date().timeIntervalSince(started) * 1000 }
    if minWait > 0 { Self.pause(until: started.addingTimeInterval(minWait / 1000)) }
    var tracker = ScreenSettle.Tracker(quietMs: quiet, tolerance: tolerance)
    var stable = false
    var last: (pixels: [UInt8], width: Int, height: Int)?
    var failure: String?
    var captureMs = 0.0
    while elapsedMs() < budget {
      let before = elapsedMs()
      guard let frame = captureGrayFrame(&failure) else { break }
      captureMs = elapsedMs() - before
      last = frame
      if tracker.add(frame.pixels, atMs: elapsedMs()) {
        stable = true
        break
      }
      Self.pause(until: Date().addingTimeInterval(0.03))
    }
    var value: [String: Any] = [
      "stable": stable,
      "waited_ms": Int(elapsedMs()),
      "frames": tracker.frames,
      "changed_px": tracker.lastChanged == Int.max ? -1 : tracker.lastChanged,
      "capture_ms": Int(captureMs),
      "budget_ms": Int(budget),
    ]
    if let last {
      value["blank"] = ScreenSettle.isBlank(last.pixels, width: last.width, height: last.height)
    }
    if let failure { value["error"] = failure }
    return .value(value)
  }

  /// Waits: spins the run loop on main (XCTest replies route through it), sleeps elsewhere.
  static func pause(until date: Date) {
    if Thread.isMainThread {
      RunLoop.current.run(until: date)
    } else {
      let seconds = date.timeIntervalSinceNow
      if seconds > 0 { Thread.sleep(forTimeInterval: seconds) }
    }
  }

  /// One small grayscale capture, taken off the main thread. The result comes back through a
  /// lock, not the main queue: this handler already runs inside a main-queue block, so a block
  /// queued behind it would only run after it returned. Main keeps spinning its run loop meanwhile
  /// (a capture reply can be routed through it).
  private func captureGrayFrame(_ failure: inout String?) -> (pixels: [UInt8], width: Int, height: Int)? {
    if !Thread.isMainThread {
      // The capture lane: nothing to keep spinning, capture inline.
      var width: UInt = 0, height: UInt = 0
      var message: NSString?
      let frame: (pixels: [UInt8], width: Int, height: Int)? = autoreleasepool {
        guard let data = IPURBridge.grayScreen(withMaxSide: 160, width: &width, height: &height, error: &message)
        else { return nil }
        return ([UInt8](data), Int(width), Int(height))
      }
      if frame == nil { failure = (message as String?) ?? "capture failed" }
      return frame
    }
    final class Box {
      let lock = NSLock()
      var done = false
      var frame: (pixels: [UInt8], width: Int, height: Int)?
      var error: String?
    }
    let box = Box()
    DispatchQueue.global(qos: .userInitiated).async {
      var width: UInt = 0, height: UInt = 0
      var message: NSString?
      let frame: (pixels: [UInt8], width: Int, height: Int)? = autoreleasepool {
        guard let data = IPURBridge.grayScreen(withMaxSide: 160, width: &width, height: &height, error: &message)
        else { return nil }
        return ([UInt8](data), Int(width), Int(height))
      }
      box.lock.lock()
      box.frame = frame
      box.error = frame == nil ? (message as String?) ?? "capture failed" : nil
      box.done = true
      box.lock.unlock()
    }
    let deadline = Date().addingTimeInterval(3)
    while Date() < deadline {
      box.lock.lock()
      let done = box.done
      box.lock.unlock()
      if done { break }
      RunLoop.current.run(mode: .default, before: Date().addingTimeInterval(0.002))
    }
    box.lock.lock()
    defer { box.lock.unlock() }
    guard box.done else {
      failure = "capture timed out"
      return nil
    }
    if let error = box.error { failure = error }
    return box.frame
  }

  // MARK: - Alerts

  func cachedAlert() -> FoundAlert? {
    if let cache = alertCache, Date().timeIntervalSince(cache.at) < 1.0 { return cache.alert }
    let found = findAlert()
    alertCache = (Date(), found)
    return found
  }

  private func alertText() throws -> HTTPResponse {
    guard let alert = cachedAlert() else { throw RunnerError.noSuchAlert() }
    return .value(alert.text)
  }

  private func alertButtons() throws -> HTTPResponse {
    guard let alert = cachedAlert() else { throw RunnerError.noSuchAlert() }
    return .value(alert.buttons.map(\.label))
  }

  /// runner picks the last button to accept and the first to dismiss when no name is given.
  private func alertPress(_ request: HTTPRequest, accept: Bool) throws -> HTTPResponse {
    let body = (try? request.jsonObject()) ?? [:]
    alertCache = nil
    guard let alert = findAlert() else { throw RunnerError.noSuchAlert() }
    let button: (label: String, rect: CGRect)?
    if let name = body["name"] as? String, !name.isEmpty {
      button = alert.buttons.first { $0.label == name }
        ?? alert.buttons.first { $0.label.localizedCaseInsensitiveCompare(name) == .orderedSame }
      guard button != nil else {
        throw RunnerError.notFound(
          "alert has no button '\(name)' (buttons: \(alert.buttons.map(\.label).joined(separator: ", ")))")
      }
    } else {
      button = accept ? alert.buttons.last : alert.buttons.first
    }
    guard let button else { throw RunnerError.failed("the alert has no buttons") }
    try tapPoint(CGPoint(x: button.rect.midX, y: button.rect.midY))
    alertCache = nil
    // A tap on an alert button can land without effect; confirm the same alert went away.
    let deadline = Date().addingTimeInterval(0.6)
    var stillShown = true
    while Date() < deadline {
      RunLoop.current.run(until: Date().addingTimeInterval(0.15))
      guard let now = findAlert() else { stillShown = false; break }
      if !AlertMatch.same(now.text, now.buttons.map(\.label), alert.text, alert.buttons.map(\.label)) {
        stillShown = false
        break
      }
    }
    alertCache = nil
    if stillShown {
      throw RunnerError.failed("tapped '\(button.label)' but the alert is still on screen")
    }
    return .value(NSNull())
  }
}
