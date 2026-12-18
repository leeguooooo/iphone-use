#!/usr/bin/env python3
"""Exercise production source/element-tree guards without XCTest or a device."""
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "runner/IPhoneUseRunner/IPhoneUseRunnerUITests"

def block(text, marker):
    start = text.index(marker)
    end = text.index("{", start) + 1
    depth = 1
    while depth:
        if text[end] == "{": depth += 1
        elif text[end] == "}": depth -= 1
        end += 1
    return text[start:end]

tests = (SOURCE / "RunnerTests.swift").read_text()
routes = (SOURCE / "RunnerRoutes.swift").read_text()
error = block((SOURCE / "RunnerHTTP.swift").read_text(), "struct RunnerError: Error")
program = r'''
import Foundation
final class AXRoot: NSObject { let pid: Int32; init(_ pid:Int32) { self.pid=pid } }
var snapshots=0, privateReads=0, privateWorks=true
var monitoredPID:Int32?=42, fallbackPID:Int32=1
final class XCUIElementSnapshot: NSObject {}
enum ScreenOrientation { static func landscapeRoot(_ root:Any,screen:CGSize) -> Any? { nil } }
final class XCUIApplication {
  let processID:Int32
  init(pid:Int32) { processID=pid }
  init(bundleIdentifier:String) { processID=fallbackPID }
  func snapshot() throws -> XCUIElementSnapshot { snapshots += 1;return XCUIElementSnapshot() }
}
let IPURTreeTimedOutKey="timedOut", IPURTreeBudgetExhaustedKey="budgetExhausted"
let IPURTreeOkKey="ok", IPURTreeRootKey="root", IPURTreeErrorKey="error", IPURTreeTruncatedKey="truncated"
enum IPURBridge {
  static func pid(forAXElement element:AnyObject) -> Int32 { (element as? AXRoot)?.pid ?? 0 }
  static func pid(for application:XCUIApplication) -> Int32 { application.processID }
  static func bundleID(forPID pid:Int32) -> String? { pid > 0 ? "synthetic.app" : nil }
  static func application(forPID pid:Int32) -> XCUIApplication? { monitoredPID.map {XCUIApplication(pid:$0)} }
  static func performWithoutQuiescence(_ application:XCUIApplication, block:() -> Void) { block() }
  static func runnerTree(forAXElement element:AnyObject,maxDepth:Int,maxNodes:Int,extensionCallLimit:Int,
      rememberKey:String?,includeElements:Bool=false,budgetMs:Int=0) -> [String:Any] {
    privateReads += 1
    return privateWorks ? ["ok":true,"root":["type":"Application"],"truncated":false] : ["ok":false,"error":"synthetic failure"]
  }
  static func runnerTree(forSnapshot snapshot:AnyObject,maxNodes:Int,includeElements:Bool=false) -> [String:Any] {
    ["ok":true,"root":["type":"Application"],"truncated":false]
  }
}
struct HTTPRequest { var query:[String:String]=[:] }
struct HTTPResponse {
  var body:Any
  var headers:[String:String]
  static func value(_ body:Any,headers:[String:String]=[:]) -> HTTPResponse { HTTPResponse(body:body,headers:headers) }
}
final class UINode {
  let pid:Int32
  init(raw:[String:Any],parent:UINode?,pid:Int32,treeComplete:Bool) { self.pid=pid }
}
'''
program += error + "\n"
program += r'''
final class RunnerTests {
  static let springBoardBundleID="com.apple.springboard"
  static let defaultMaxDepth=64, defaultMaxNodes=5000, defaultExtensionCalls=8
  var recordedIssues:[String]=[]
'''
program += block(tests, "  struct Foreground {") + "\n"
program += r'''
  var selected = Foreground(element:nil,pid:0)
  func foreground() -> Foreground { selected }
  func treeHeaders(_ tree:[String:Any],backend:String,pid:Int32) -> [String:String] { ["pid":String(pid)] }
  // Portrait fixture: the landscape correction leaves every tree as it is.
  func windowSizePoints() -> CGSize { CGSize(width:390,height:844) }
  func landscapeTree(_ tree:[String:Any],target:Foreground,bounded:Bool,includeElements:Bool,
    allowRetry:Bool=true) -> [String:Any] { tree }
  func alertBesideTree(_ root:[String:Any]?,pid:Int32,scanSpringBoard:Bool) -> String? { nil }
'''
program += block(tests, "  func source(") + "\n"
program += block(routes, "  func foregroundTree(") + "\n}\n"
program += r'''
var checks=0
func check(_ value:Bool,_ message:String) {
  checks += 1
  if !value { fatalError(message) }
}
func call(_ runner:RunnerTests,_ route:Int) throws {
  if route == 2 { _ = try runner.foregroundTree() }
  else { _ = try runner.source(HTTPRequest(query:route == 1 ? ["backend":"xcui"] : [:])) }
}
func refused(_ runner:RunnerTests,_ route:Int) {
  do { try call(runner,route);fatalError("unproven foreground returned a tree") }
  catch let error as RunnerError { check(error.status == 409 && error.code == "foreground_unproven","named foreground refusal") }
  catch { fatalError("unexpected error: \(error)") }
  check(snapshots == 0 && privateReads == 0,"refusal happens before either tree provider")
}
for route in 0..<3 {
  let runner=RunnerTests()
  snapshots=0;privateReads=0
  runner.selected = .init(element:nil,pid:0)
  refused(runner,route)
  runner.selected = .init(element:AXRoot(99),pid:42)
  refused(runner,route)
  runner.selected = .init(element:nil,pid:42)
  monitoredPID=1
  refused(runner,route)
  monitoredPID=nil;fallbackPID=1
  refused(runner,route)
  monitoredPID=42
  snapshots=0;privateReads=0;privateWorks=true
  runner.selected = .init(element:AXRoot(42),pid:42)
  try call(runner,route)
  check(snapshots + privateReads == 1,"a proven foreground reads exactly one provider")
  snapshots=0;privateReads=0;privateWorks=false
  try call(runner,route)
  check(snapshots == 1,"proven PID may use public fallback")
  privateWorks=true
}
print("native foreground guards: \(checks) checks passed (synthetic AX, no UI)")
'''
with tempfile.TemporaryDirectory(prefix="ipu-foreground-guards-") as work:
    path = Path(work)
    (path / "main.swift").write_text(program)
    subprocess.run(["xcrun","swiftc",str(path/"main.swift"),"-o",str(path/"probe")],check=True)
    subprocess.run([str(path/"probe")],check=True)
