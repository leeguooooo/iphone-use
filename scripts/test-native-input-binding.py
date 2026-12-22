#!/usr/bin/env python3
"""Execute production binding/clear logic with synthetic AX and dispatch callbacks."""
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / 'runner/IPhoneUseRunner/IPhoneUseRunnerUITests'


def block(source, marker):
    start = source.index(marker)
    end = source.index('{', start) + 1
    depth = 1
    while depth:
        if source[end] == '{': depth += 1
        elif source[end] == '}': depth -= 1
        end += 1
    return source[start:end]


def statement(source, marker):
    """A declaration that ends where its parentheses balance, such as `static let x = T(...)`."""
    start = source.index(marker)
    end = source.index('(', start) + 1
    depth = 1
    while depth:
        if source[end] == '(': depth += 1
        elif source[end] == ')': depth -= 1
        end += 1
    return source[start:end]


routes = (SOURCE / 'RunnerRoutes.swift').read_text()
methods = '\n'.join(block(routes, '  private func ' + name + '(').replace('private func', 'func', 1)
                    for name in ['pastePair', 'inputTarget', 'checkInputTarget', 'checkedInputTarget',
                                 'boundKeys', 'boundClearState', 'clearBoundInput',
                                 'selectedInputTarget', 'checkedReplacementTarget', 'focusReplacementTarget'])
# boundKeys waits for the keyboard and reads the field around typing with these production members.
methods += '\n' + statement(routes, '  static let keyboardNotReady = RunnerError(')
methods += '\n' + block(routes, '  static func completeText(')
elements_source = (SOURCE / 'RunnerElements.swift').read_text()
helpers = '\n'.join(block(elements_source, marker) for marker in [
    'enum InputTargetCheck', 'enum ElementOwnership {', 'struct KeyboardSettle {',
    'enum TypedTextCheck {', 'enum ElementFrameStability {'])
error = block((SOURCE / 'RunnerHTTP.swift').read_text(), 'struct RunnerError: Error')
program = r'''
import Foundation
import CoreGraphics
import CoreFoundation
final class UINode {
  var parent: UINode?
  var children: [UINode] = []
  var rect = CGRect(x: 0, y: 0, width: 100, height: 40)
  var placeholder: String?
  var value: String?
  var label: String?
  var identifier: String?
  var visible = true
  var center: CGPoint { CGPoint(x: rect.midX, y: rect.midY) }
  func isVisible(screen: CGSize) -> Bool { visible }
  var type = "XCUIElementTypeTextField"
  var isFocused = true
  var isEnabled: Bool? = true
  var editableState: Bool?
  var pid: Int32 = 42
  var axElement: AnyObject? = NSObject()
  var treeComplete = true
  var nodes: [UINode] = []
  func descendants() -> [UINode] { nodes }
}
struct HTTPRequest {
  var query: [String:String] = [:]
  var body: [String:Any] = [:]
  func jsonObject() throws -> [String:Any] { body }
}
struct HTTPResponse {
  var value: Any; var headers: [String:String]
  static func value(_ value: Any, headers: [String:String] = [:]) -> HTTPResponse {
    HTTPResponse(value: value, headers: headers)
  }
}
final class Registry {
  var entries: [String:UINode] = [:]
  func register(_ node: UINode) -> String { let id = UUID().uuidString; entries[id] = node; return id }
  func prune() {}
  func renew(_ id:String, node:UINode) { if entries[id] != nil { entries[id] = node } }
  func owner(_ id:String) -> Int32? { nil }
}
var shortKeys: String? = "delete"
var canSelect = true
var selectionConfirmed = true
var selectionWrong = false
var selectionCalls = 0
var focusTaps = 0
var focusEffect: (() -> Void)?
var focusError: String?
enum IPURBridge {
  static func invalidateRequestCache() {}
  static func sameAXElement(_ a:AnyObject, _ b:AnyObject) -> Bool { a === b }
  static func pid(forAXElement element:AnyObject) -> Int32 { 42 }
  static func synthesizeFocusTap(forAXElement element:AnyObject,at point:CGPoint,pid:Int32,
      allowDispatch:() -> Bool) -> String? {
    guard allowDispatch() else { return "blocked" }
    focusTaps += 1;focusEffect?();return focusError
  }
  static func shortClearKeys(for element:AnyObject,error:inout NSString?) -> String? { shortKeys }
  static func textSelection(for element:AnyObject,error:inout NSString?) -> [String:NSNumber]? {
    ["can_select":NSNumber(value:canSelect),"location":NSNumber(value:selectionWrong && selectionCalls>0 ? 1 : 0),"length":3,"utf16_length":3]
  }
  static func selectAllText(for element:AnyObject,pid:Int32,retryState:[String:Any]?,error:inout NSString?) -> [String:Any]? {
    selectionCalls += 1
    return ["confirmed":selectionConfirmed,"utf16_length":3]
  }
}
'''
program += error + '\n' + helpers
program += r'''
final class RunnerTests {
  let elements = Registry()
  let node = UINode()
  let root = UINode()
  var inputBinding: String?
  var foregroundPID: Int32 = 42
  var fullValue: [String:Any] = ["value":"old", "complete":true]
  var sends = 0
  var lastMapKeys: Bool?
  var afterSend: (() -> Void)?
  var focusBlocked = false
  // Synthetic keyboard verdict. KeyboardSettle's frame logic has its own Runner unit checks.
  var keyboard = KeyboardSettle.Verdict.absent
  var keyboardWaits = 0
  // Characters the synthetic field drops, like keys sent while the keyboard is still arriving.
  var droppedKeys = 0
  init() { root.nodes = [node] }
  func foregroundTree() throws -> UINode { root }
  func foreground() -> (pid:Int32, unused:Bool) { (foregroundPID,true) }
  func windowSizePoints() -> CGSize { CGSize(width:390,height:844) }
  // Synthetic external complete-scene/hit-test decision. Its production
  // occlusion predicate is covered by the separate Runner unit checks.
  func replacementFocusPointAllowed(_ token:String,original:UINode,point:CGPoint) -> Bool {
    !focusBlocked && inputBinding == token && foregroundPID == original.pid && node.visible
  }
  func freshNode(_ id:String) throws -> UINode {
    guard let node = elements.entries[id] else { throw RunnerError.failed("stale") }; return node
  }
  // Polling and optional AX state transport have dedicated element-evidence tests.
  func actionNode(_ id:String, editing:Bool) throws -> UINode { try freshNode(id) }
  func editableEvidence(_ node:UINode) -> Bool? { node.editableState }
  var readbackValues: [[String:Any]] = []
  var valueReadIDs: [String] = []
  func fullElementValue(_ id:String, limit:Int) throws -> [String:Any] {
    valueReadIDs.append(id)
    if sends > 0 && !readbackValues.isEmpty { return readbackValues.removeFirst() }
    return fullValue
  }
  func waitForKeyboard(timeout: TimeInterval = 2.5) -> KeyboardSettle.Verdict { keyboardWaits += 1; return keyboard }
  func typeIntoFocus(_ text:String, frequency:UInt, mapKeys:Bool = true, targetPID:Int32?) throws -> String {
    precondition(targetPID == 42); sends += 1; lastMapKeys = mapKeys
    if text.contains("delete") { fullValue = ["value":"", "complete":true] }
    else if let value = fullValue["value"] as? String {
      fullValue["value"] = value + String(text.dropFirst(min(droppedKeys, text.count)))
    }
    afterSend?(); return "synthetic"
  }
}
enum XCUIKeyboardKey {
  struct Key { var rawValue: String }
  static let delete = Key(rawValue:"delete")
}
extension RunnerTests {
'''
program += methods + '\n}\n'
program += r'''
var checks = 0
func check(_ value:Bool,_ message:String) { checks += 1; if !value { print("FAIL: \(message)");exit(1) } }
func token(_ r:RunnerTests) throws -> String {
  let response = try r.inputTarget(HTTPRequest())
  return (response.value as! [String:String])["token"]!
}
func refused(_ run:() throws -> Void, status:Int,_ message:String) {
  do {try run();check(false,message)}
  catch let e as RunnerError {check(e.status == status,message)}
  catch {check(false,"unexpected error: \(error)")}
}
do {
  let pair = RunnerTests()
  let base = UINode()
  pair.node.placeholder = "area"; base.placeholder = "area"
  base.value = "area"; base.isFocused = false
  pair.root.nodes.append(base)
  check(pair.pastePair(pair.node)?.0 === base, "native editor linked to one web anchor")
  pair.root.nodes = [base]
  check(pair.pastePair(pair.node, anchor: base)?.0 === base, "original anchor survives editor loss")
  let impostor = UINode()
  impostor.placeholder = base.placeholder; impostor.value = base.value; impostor.isFocused = false
  pair.root.nodes = [impostor]
  check(pair.pastePair(pair.node, anchor: base) == nil, "identical geometry cannot substitute a different AX handle")
  pair.root.nodes = [base, impostor]
  check(pair.pastePair(pair.node, anchor: base) == nil, "ambiguous anchor refused")
  pair.root.nodes = [base]
  base.rect.origin.x += 5
  check(pair.pastePair(pair.node, anchor: base) == nil, "moved field refused")
  base.rect.origin.x -= 5
  let secure = UINode(); secure.type = "XCUIElementTypeSecureTextField"
  pair.root.nodes = [base,secure]
  check(pair.pastePair(pair.node, anchor: base) == nil, "different focus refused")
}
let r = RunnerTests();let t = try token(r)
_ = try r.boundKeys("once",token:t,frequency:60)
check(r.sends == 1,"one bound dispatch")
do {
  let r = RunnerTests();let t = try token(r)
  _ = try r.boundKeys("\u{E007}",token:t,frequency:60)
  check(r.lastMapKeys == false,"bound text never maps private-use input into Return or editing keys")
}
for reason in 0..<8 {
  let r = RunnerTests();let t = try token(r)
  switch reason {
    case 0:r.node.isFocused = false
    case 1:r.node.isEnabled = false
    case 2:r.node.isEnabled = nil
    case 3:r.foregroundPID = 99
    case 4:r.node.axElement = nil
    case 5:r.inputBinding = nil
    case 6:r.node.type = "XCUIElementTypeSecureTextField"
    default:r.elements.entries.removeAll()
  }
  refused({_ = try r.boundKeys("stop",token:t,frequency:60)},status:400,"preflight refusal \(reason)")
  check(r.sends == 0,"preflight sends nothing \(reason)")
}
for reason in 0..<3 {
  let r = RunnerTests()
  if reason == 0 {r.root.treeComplete = false}
  if reason == 1 {r.root.nodes = [r.node,UINode()]}
  if reason == 2 {r.root.nodes = []}
  refused({_ = try token(r)},status:400,"unproven unique target refused")
  check(r.inputBinding == nil,"failed bind retains no old target")
}
do {
  let r = RunnerTests();let t = try token(r);r.afterSend = {r.node.isFocused = false}
  let response = try r.boundKeys("once",token:t,frequency:60)
  check((response.value as? [String:Bool])?["verified"] == true,"focus may advance after the original field accepted input")
  refused({_ = try r.boundKeys("twice",token:t,frequency:60)},status:400,"advanced focus blocks further typing")
  check(r.sends == 1,"focus advance never retypes or sends to the next field")
}
do {
  let r = RunnerTests();let t = try token(r)
  _ = try r.clearBoundInput(t)
  check(r.sends == 1,"clear dispatches once and verifies full empty value")
}
do {
  let r = RunnerTests();let t = try token(r)
  let response = try r.boundKeys("ab.c12x",token:t,frequency:60)
  check(r.keyboardWaits == 1 && r.sends == 1,"bound text waits for the keyboard once, then types once")
  check(response.headers["X-IPU-Keyboard"] == "absent","bound text reports the keyboard verdict")
  check(r.fullValue["value"] as? String == "oldab.c12x","synthetic field received every key")
}
do {
  let r = RunnerTests();let t = try token(r)
  r.fullValue = ["value":"999999", "complete":true]
  r.afterSend = {r.fullValue = ["value":"123456", "complete":true]}
  let response = try r.boundKeys("123456",token:t,frequency:60)
  check((response.value as? [String:Bool])?["verified"] == true,"same-length replacement is verified")
  check(r.sends == 1,"replacement was typed exactly once")
}
do {
  let r = RunnerTests();let t = try token(r)
  r.readbackValues = [["value":"old", "complete":true],["value":"old", "complete":true]]
  let response = try r.boundKeys("123456",token:t,frequency:60)
  check((response.value as? [String:Bool])?["verified"] == true,"delayed AX updates are reread")
  check(r.sends == 1 && r.valueReadIDs.count == 4,"one write and bounded reads only")
  check(r.valueReadIDs.allSatisfy {$0 == t},"every read stays on the bound field")
}
do {
  let r = RunnerTests();let t = try token(r);r.afterSend = {r.foregroundPID = 99}
  refused({_ = try r.boundKeys("123456",token:t,frequency:60)},status:500,"another app invalidates readback")
  check(r.sends == 1 && r.inputBinding == nil,"app change never retypes or keeps the binding")
}
do {
  let r = RunnerTests();let t = try token(r);r.keyboard = .wait
  refused({_ = try r.boundKeys("ab.c12x",token:t,frequency:60)},status:400,"unsettled keyboard refuses before any key")
  check(r.sends == 0,"keyboard_not_ready sends nothing")
}
do {
  let r = RunnerTests();let t = try token(r);r.droppedKeys = 5
  refused({_ = try r.boundKeys("ab.c12x",token:t,frequency:60)},status:500,"short plain-field text is an unknown outcome")
  check(r.sends == 1,"text_short never retypes")
}
do {
  let r = RunnerTests();let t = try token(r);r.droppedKeys = 5;r.fullValue = ["value":"old", "complete":false]
  refused({_ = try r.boundKeys("ab.c12x",token:t,frequency:60)},status:500,"incomplete readback cannot verify input")
  check(r.sends == 1,"an incomplete value read never resends the text")
}
for full in [[String:Any](),["value":"", "complete":false],["complete":true]] {
  let r = RunnerTests();let t = try token(r);r.fullValue = full
  refused({_ = try r.clearBoundInput(t)},status:400,"unknown clear value refused")
  check(r.sends == 0,"unproven value never authorizes deletion")
}
do {
  let r = RunnerTests();let t = try token(r);r.afterSend = {r.node.isFocused = false}
  refused({_ = try r.clearBoundInput(t)},status:500,"clear postflight is unknown")
  check(r.sends == 1 && r.inputBinding == nil,"clear never refocuses or replays")
}
shortKeys = nil;selectionCalls = 0
 do {
  let r = RunnerTests();let t = try token(r)
  _ = try r.clearBoundInput(t)
  check(selectionCalls == 1 && r.sends == 1,"confirmed Select All clears with one deletion")
 }
 for reason in 0..<3 {
  selectionCalls = 0;canSelect = reason != 0;selectionConfirmed = reason != 1;selectionWrong = reason == 2
  let r = RunnerTests();let t = try token(r)
  refused({_ = try r.clearBoundInput(t)},status:reason == 0 ? 400 : 500,"selection uncertainty/refusal stops clear")
  check(r.sends == 0,"unproven selection never dispatches deletion")
  check(selectionCalls <= 1,"selection is never retried")
 }
 shortKeys = "delete";canSelect = true;selectionConfirmed = true;selectionWrong = false
for path in ["/session/s/wda/keys","/session/s/wda/paste","/session/s/element/id/clear"] {
  check(InputTargetCheck.preservesBinding(path:path,binding:"id",body:["inputTarget":"id"]),"bound route preserves token")
}
for path in ["/tap","/home","/session/s/wda/keys","/session/s/element/other/clear"] {
  check(!InputTargetCheck.preservesBinding(path:path,binding:"id",body:["inputTarget":"other"]),"another mutation invalidates token")
}
for focused in [true,false] {
  let r=RunnerTests();r.node.isFocused=focused;let selected=r.elements.register(r.node)
  focusTaps=0;focusError=nil;focusEffect={r.node.isFocused=true}
  let response=try r.selectedInputTarget(selected,HTTPRequest(body:["multiline":false]))
  let bound=(response.value as! [String:String])["token"]!
  check(r.inputBinding == bound && r.elements.entries[bound] === r.node,"selected original stays bound")
  check(focusTaps == (focused ? 0 : 1) && r.sends == 0,"at most one initial focus tap; no text yet")
  _ = try r.clearBoundInput(bound)
  check(r.sends == 1,"selected binding supports confirmed clear")
}
for reason in 0..<4 {
  let r=RunnerTests();r.node.isFocused=false;let selected=r.elements.register(r.node)
  focusTaps=0;focusError=reason == 3 ? "unknown tap" : nil
  r.focusBlocked = reason == 0
  focusEffect={
    r.node.isFocused=true
    if reason == 1 {r.inputBinding=nil}
    if reason == 2 {r.foregroundPID=99}
  }
  refused({_ = try r.selectedInputTarget(selected,HTTPRequest(body:["multiline":false]))},status:500,"selected focus uncertainty stops")
  check(focusTaps <= 1 && r.sends == 0 && r.inputBinding == nil,"no rebind, typing or fallback after focus failure")
}
for kind in ["XCUIElementTypeSecureTextField","XCUIElementTypeButton"] {
  let r=RunnerTests();r.node.type=kind;let selected=r.elements.register(r.node);focusTaps=0
  refused({_ = try r.selectedInputTarget(selected,HTTPRequest(body:["multiline":false]))},status:400,"ineligible selected input refuses")
  check(focusTaps == 0 && r.sends == 0,"ineligible target never dispatches")
}
do {
  let r=RunnerTests();let selected=r.elements.register(r.node);focusTaps=0
  refused({_ = try r.selectedInputTarget(selected,HTTPRequest(body:["multiline":true]))},status:400,"single-line field rejects newline before focus")
  check(focusTaps == 0 && r.sends == 0,"newline refusal never dispatches")
}
focusEffect=nil;focusError=nil
for body: [String:Any] in [[:],["multiline":1],["multiline":"false"]] {
  let r=RunnerTests();let selected=r.elements.register(r.node);focusTaps=0
  refused({_ = try r.selectedInputTarget(selected,HTTPRequest(body:body))},status:400,"invalid selected target body refuses")
  check(focusTaps == 0 && r.sends == 0,"invalid target body never dispatches")
}
do {
  let r=RunnerTests(); let token=r.elements.register(r.node); r.inputBinding=token
  r.node.editableState=false
  refused({_ = try r.boundKeys("blocked",token:token,frequency:60)},status:400,"explicit read-only binding refuses text")
  check(r.sends == 0,"read-only target received input")
}
print("Native input binding: \(checks) production-logic checks passed; synthetic services only")
'''
with tempfile.TemporaryDirectory(prefix='ipu-input-binding-') as folder:
    path = Path(folder)
    (path / 'main.swift').write_text(program)
    subprocess.run(['xcrun', 'swiftc', str(path / 'main.swift'), '-o', str(path / 'probe')], check=True)
    subprocess.run([str(path / 'probe')], check=True)
