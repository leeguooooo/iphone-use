#!/usr/bin/env python3
"""Execute the production Swift source route against synthetic AX/XCUI providers.

Compiles the verbatim source handler and header builder; verifies which native
provider is invoked after failure/exhaustion. No XCTest, Simulator or phone.
"""
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
src = (ROOT / 'runner/IPhoneUseRunner/IPhoneUseRunnerUITests/RunnerTests.swift').read_text()
route = src[src.index('  func source(_ request:'):src.index('  /// The system-alert answer')]
headers = src[src.index('  func treeHeaders('):src.index('  // MARK: - Gestures')]
fixture = r'''
import Foundation
let IPURTreeTimedOutKey="timedOut"
let IPURTreeOkKey="ok", IPURTreeRootKey="root", IPURTreeErrorKey="error"
let IPURTreeNodeCountKey="nodeCount", IPURTreeDepthKey="depth", IPURTreeTruncatedKey="truncated"
let IPURTreeExtensionCallsKey="extensionCalls", IPURTreeBudgetExhaustedKey="budgetExhausted"
struct HTTPRequest { var query:[String:String] }
struct HTTPResponse {
  var headers:[String:String]
  static func value(_ value:Any,headers:[String:String]=[:])->Self { Self(headers:headers) }
}
enum RunnerError:Error { case failure(String)
  static func failed(_ text:String)->Self { .failure(text) }
}
final class XCUIElementSnapshot {}
enum ScreenOrientation { static func landscapeRoot(_ root:Any,screen:CGSize)->Any? { nil } }
final class App {
  func snapshot() throws -> XCUIElementSnapshot { Stats.xcui += 1; return XCUIElementSnapshot() }
}
enum Stats {
  static var mode="fail", privateAvailable=true, ax=0, xcui=0, alerts=0
  static var depth=0,nodes=0,budget=0,extensions=0
  static func reset(_ mode:String,available:Bool=true) {
    self.mode=mode;privateAvailable=available;ax=0;xcui=0;alerts=0
  }
}
struct Target {
  var pid:Int32=100
  func checkedElement() throws -> AnyObject? {
    if Stats.mode=="slowForeground" { Thread.sleep(forTimeInterval:2.01) }
    return Stats.privateAvailable ? NSObject() : nil
  }
  func checkedApplication() throws -> App { App() }
}
enum IPURBridge {
  static func runnerTree(forAXElement:AnyObject,maxDepth:Int,maxNodes:Int,extensionCallLimit:Int,
    rememberKey:String?,includeElements:Bool,budgetMs:Int)->[String:Any] {
    Stats.ax+=1;Stats.depth=maxDepth;Stats.nodes=maxNodes;Stats.budget=budgetMs;Stats.extensions=extensionCallLimit
    if Stats.mode=="ok" || Stats.mode=="slowOk" {
      return ["ok":true,"root":[:],"truncated":Stats.mode=="slowOk","budgetExhausted":Stats.mode=="slowOk"]
    }
    return ["ok":false,"error":"synthetic failure","budgetExhausted":Stats.mode=="expired","timedOut":Stats.mode=="ipcTimeout"]
  }
  static func runnerTree(forSnapshot:AnyObject,maxNodes:Int)->[String:Any] {
    ["ok":true,"root":[:],"truncated":false]
  }
  static func performWithoutQuiescence(_ app:App,_ body:()->Void) { body() }
}
final class Harness {
  static let defaultMaxDepth=64,defaultMaxNodes=5000,defaultExtensionCalls=20
  var recordedIssues:[String]=[]
  func foreground()->Target { Target() }
  // Portrait fixture: the landscape correction leaves every tree as it is.
  func windowSizePoints()->CGSize { CGSize(width:390,height:844) }
  func landscapeTree(_ tree:[String:Any],target:Target,bounded:Bool,includeElements:Bool,
    allowRetry:Bool=true)->[String:Any] { tree }
  func alertBesideTree(_ root:[String:Any]?,pid:Int32,scanSpringBoard:Bool)->String? {
    Stats.alerts+=1; return "synthetic alert"
  }
__ROUTE__
__HEADERS__
}
func check(_ value:Bool,_ message:String) { if !value { fatalError(message) } }
let harness=Harness()
func refused(_ query:[String:String],_ message:String) {
  do { _=try harness.source(HTTPRequest(query:query)); fatalError("unexpected source success") }
  catch { check(String(describing:error).contains(message),"wrong failure: \(error)") }
  check(Stats.xcui==0,"an unbounded XCUI snapshot was invoked")
}
Stats.reset("fail")
refused(["max_depth":"8","max_nodes":"500"],"bounded_source_unavailable")
check(Stats.ax==1 && Stats.depth==8 && Stats.nodes==500 && (1...2000).contains(Stats.budget) && Stats.extensions==0,"bounded request did not retain native caps")
Stats.reset("fail",available:false)
refused(["max_nodes":"500"],"bounded_source_unavailable")
check(Stats.ax==0,"missing AX capability must not start a native request")
Stats.reset("expired")
refused([:],"source_work_budget_exhausted")
check(Stats.ax==1 && (1...8000).contains(Stats.budget),"default read did not share the budget")
Stats.reset("fail")
_ = try harness.source(HTTPRequest(query:[:]))
check(Stats.ax==1 && Stats.xcui==1,"legacy fast-failure fallback was lost")
Stats.reset("slowOk")
let partial = try harness.source(HTTPRequest(query:["max_depth":"8","alert_scan":"1"]))
check(Stats.xcui==0 && Stats.alerts==0,"expired source started more native work")
check(partial.headers["X-IPU-Tree-Complete"]=="0" && partial.headers["X-IPU-Snapshot-Budget-Exhausted"]=="1","partial exhausted coverage was lost")
Stats.reset("ok")
let complete = try harness.source(HTTPRequest(query:["max_depth":"8"]))
check(complete.headers["X-IPU-Tree-Complete"]=="1" && Stats.xcui==0,"complete small tree was lost")
Stats.reset("fail")
refused(["max_depth":"8","backend":"xcui"],"bounded_source_unavailable")
check(Stats.ax==0,"explicit XCUI request unexpectedly invoked AX")
Stats.reset("slowForeground")
refused(["max_depth":"8"],"source_work_budget_exhausted")
check(Stats.ax==0,"expired foreground resolution must not start the source snapshot")
Stats.reset("ipcTimeout")
refused([:],"source_ax_timeout")
check(Stats.ax==1,"AX IPC timeout must not enter another snapshot path")
print("native source budget: 9 scenarios passed (production Swift route, synthetic providers only)")
'''.replace('__ROUTE__', route).replace('__HEADERS__', headers)
with tempfile.TemporaryDirectory(prefix='ipu-native-source-budget-') as work:
    path = Path(work)
    (path / 'main.swift').write_text(fixture)
    subprocess.run(['xcrun', 'swiftc', str(path / 'main.swift'), '-o', str(path / 'probe')], check=True)
    subprocess.run([str(path / 'probe')], check=True)
