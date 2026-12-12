#!/usr/bin/env python3
"""Execute the production Objective-C tree walk with a bounded synthetic AX provider.

No XCTest, Simulator, phone, or UI. Geometry is stubbed; tree traversal and
coverage decisions are compiled verbatim from IPURBridge.m.
"""
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
src = (ROOT / 'runner/IPhoneUseRunner/IPhoneUseRunnerUITests/IPURBridge.m').read_text()

def between(start, end):
    return src[src.index(start):src.index(end, src.index(start))]

prefix = r'''
#import <Foundation/Foundation.h>
@interface IPURBridge : NSObject
+ (id)requestSnapshotForElement:(id)e maxDepth:(NSInteger)d maxNodes:(NSInteger)n error:(NSString **)err;
+ (NSString *)elementTypeName:(NSInteger)t;
+ (int)pidForAXElement:(id)e;
+ (NSDictionary *)runnerTreeForAXElement:(id)e maxDepth:(NSInteger)d maxNodes:(NSInteger)n extensionCallLimit:(NSInteger)c rememberKey:(NSString *)k;
+ (NSDictionary *)runnerTreeForAXElement:(id)e maxDepth:(NSInteger)d maxNodes:(NSInteger)n extensionCallLimit:(NSInteger)c rememberKey:(NSString *)k includeElements:(BOOL)b;
+ (NSDictionary *)runnerTreeForAXElement:(id)e maxDepth:(NSInteger)d maxNodes:(NSInteger)n extensionCallLimit:(NSInteger)c rememberKey:(NSString *)k includeElements:(BOOL)b budgetMs:(NSInteger)ms;
@end
static NSInteger providerMode = 0, providerCalls = 0;
// Replace only the monotonic clock, leaving the production traversal verbatim.
// Synthetic slow calls advance time without scheduler-sensitive sleeps.
static NSTimeInterval testUptime = 100;
@interface IPURTestProcessInfo : NSObject
+ (instancetype)processInfo;
@property(readonly) NSTimeInterval systemUptime;
@end
@implementation IPURTestProcessInfo
+ (instancetype)processInfo { static id value; if (!value) value=[self new]; return value; }
- (NSTimeInterval)systemUptime { return testUptime; }
@end
#define NSProcessInfo IPURTestProcessInfo
'''
constants = '\n'.join(line for line in src.splitlines() if line.startswith('NSString *const IPUR'))
types = between('@interface IPURFrontier', '@implementation IPURBridge')
types += next(line for line in src.splitlines() if line.startswith('static NSInteger const IPURDepthLadder'))+'\n'
# The definition, not the forward declaration IPURHostedHitOwners needs.
helpers = between('static id IPURKVC(id snapshot, NSString *key)\n{', 'static NSDictionary *IPURRect')
helpers += 'static NSDictionary *IPURRect(id snapshot) { return @{}; }\n'
helpers += between('static NSString *IPURBoolString', '+ (NSDictionary<NSString *, id> *)runnerTreeForAXElement:')
method_start = src.index('+ (NSDictionary<NSString *, id> *)runnerTreeForAXElement:')
method_end = src.index('\n+ (NSDictionary<NSString *, id> *)runnerTreeForSnapshot:', method_start)
method = src[method_start:method_end]

mock = r'''
+ (NSString *)elementTypeName:(NSInteger)t { return @"XCUIElementTypeOther"; }
+ (id)requestSnapshotForElement:(id)e maxDepth:(NSInteger)d maxNodes:(NSInteger)n error:(NSString **)err {
  providerCalls++;
  if (providerMode==8) { if (err) *err=@"Error getting main window kAXErrorIPCTimeout"; return nil; }
  if (providerMode==4 || providerMode==5) testUptime += 0.02;
  if (providerMode==4 || (providerMode==6 && providerCalls==1)) return nil;
  if (d<=1) return @{@"accessibilityElement":e};
  if (providerMode==7 && [e isEqual:@"app"]) return @{@"children":@[
    @{@"children":@[@{@"accessibilityElement":@"first"}]},
    @{@"children":@[@{@"accessibilityElement":@"second"}]}]};
  if (providerMode==7) { testUptime+=0.02; return nil; }
  if ([e isEqual:@"app"]) return @{@"children":@[@{@"children":@[(providerMode==3 ? @{} : @{@"accessibilityElement":@"frontier"})]}]};
  if (providerMode == 1) return nil;
  // Model an AX implementation that silently includes subRoot in its node cap.
  NSMutableArray *children = [NSMutableArray array];
  for (NSInteger i=0; i<MIN(4, MAX(0,n-(providerMode==2 ? 0 : 1))); i++) [children addObject:@{@"identifier":@(i)}];
  return @{@"accessibilityElement":@"frontier", @"children":children};
}
@end
static void checkDepth(NSInteger depth, NSInteger cap, NSInteger calls, BOOL partial, NSInteger count) {
  NSDictionary *tree = [IPURBridge runnerTreeForAXElement:@"app" maxDepth:depth maxNodes:cap extensionCallLimit:calls rememberKey:nil includeElements:NO];
  if (![tree[@"ok"] boolValue] || [tree[@"truncated"] boolValue] != partial || [tree[@"nodeCount"] integerValue] != count || (cap<=3 && [tree[@"extensionCalls"] integerValue]!=0)) {
    NSLog(@"coverage mismatch: cap=%ld calls=%ld count=%@ truncated=%@", (long)cap, (long)calls, tree[@"nodeCount"], tree[@"truncated"]); exit(1);
  }
}
static void check(NSInteger cap, NSInteger calls, BOOL partial, NSInteger count) {
  checkDepth(3, cap, calls, partial, count);
}
int main(void) { @autoreleasepool {
  checkDepth(1, 20, 4, YES, 1); // Root-only requests cannot exhaust a frontier.
  check(6, 4, YES, 6); // Hidden descendants must not become proof of absence.
  check(20, 4, NO, 7); // Exhaustive small tree remains complete.
  check(20, 0, YES, 3); // Unexpanded depth frontier.
  check(3, 4, YES, 3); // Exhausted budget sends no extension request.
  providerMode=2;
  check(6, 4, YES, 6); // Child-only provider cap still clips at our own budget.
  providerMode=1;
  check(20, 4, YES, 3); // Failed subtree request.
  providerMode=3;
  check(20, 4, YES, 3); // Frontier has no AX element.
  providerMode=4; providerCalls=0;
  NSDictionary *failed=[IPURBridge runnerTreeForAXElement:@"app" maxDepth:64 maxNodes:20 extensionCallLimit:4 rememberKey:nil includeElements:NO budgetMs:1];
  if (providerCalls!=1 || [failed[@"ok"] boolValue] || ![failed[@"budgetExhausted"] boolValue]) abort();
  providerMode=5; providerCalls=0;
  NSDictionary *slow=[IPURBridge runnerTreeForAXElement:@"app" maxDepth:3 maxNodes:20 extensionCallLimit:4 rememberKey:nil includeElements:NO budgetMs:1];
  if (providerCalls!=1 || ![slow[@"ok"] boolValue] || ![slow[@"truncated"] boolValue] || ![slow[@"budgetExhausted"] boolValue] || [slow[@"extensionCalls"] integerValue]!=0) abort();
  providerMode=6; providerCalls=0;
  NSDictionary *fast=[IPURBridge runnerTreeForAXElement:@"app" maxDepth:64 maxNodes:20 extensionCallLimit:0 rememberKey:nil includeElements:NO budgetMs:1000];
  if (providerCalls!=2 || ![fast[@"ok"] boolValue] || [fast[@"budgetExhausted"] boolValue] || [fast[@"depth"] integerValue]!=56) abort();
  providerMode=7; providerCalls=0;
  NSDictionary *expanded=[IPURBridge runnerTreeForAXElement:@"app" maxDepth:3 maxNodes:20 extensionCallLimit:4 rememberKey:nil includeElements:NO budgetMs:1];
  if (providerCalls!=2 || ![expanded[@"ok"] boolValue] || ![expanded[@"truncated"] boolValue] || ![expanded[@"budgetExhausted"] boolValue] || [expanded[@"extensionCalls"] integerValue]!=1) abort();
  providerMode=8; providerCalls=0;
  NSDictionary *ipc=[IPURBridge runnerTreeForAXElement:@"app" maxDepth:64 maxNodes:20 extensionCallLimit:4 rememberKey:nil includeElements:NO budgetMs:1000];
  if (providerCalls!=1 || [ipc[@"ok"] boolValue] || ![ipc[@"timedOut"] boolValue] || [ipc[@"budgetExhausted"] boolValue]) abort();
  puts("native snapshot coverage: 13 cases passed (synthetic AX, no UI; includes slow-call retry/expansion budget)");
} return 0; }
'''
with tempfile.TemporaryDirectory(prefix='ipu-native-coverage-') as work:
    path = Path(work)
    (path/'probe.m').write_text(prefix+constants+types+'\n@implementation IPURBridge\n'+helpers+method+mock)
    subprocess.run(['xcrun','clang','-fobjc-arc','-fblocks','-framework','Foundation',str(path/'probe.m'),'-o',str(path/'probe')],check=True)
    subprocess.run([str(path/'probe')],check=True)
