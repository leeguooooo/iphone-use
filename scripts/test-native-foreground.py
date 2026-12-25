#!/usr/bin/env python3
"""Execute production foreground selection against synthetic AX hit providers."""
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
source = (ROOT / "runner/IPhoneUseRunner/IPhoneUseRunnerUITests/IPURBridge.m").read_text()

def block(text, marker):
    start = text.index(marker)
    end = text.index("{", start) + 1
    depth = 1
    while depth:
        if text[end] == "{": depth += 1
        elif text[end] == "}": depth -= 1
        end += 1
    return text[start:end]

methods = "\n".join(block(source, marker) for marker in [
    "+ (void)setRequestCacheEnabled:", "+ (void)invalidateRequestCache",
    "+ (void)forgetHostedOwners", "+ (nullable NSString *)lastForegroundDiagnostic",
    "+ (nullable id)foregroundApplicationElementWithProbe:(CGPoint"])
cache = "\n".join(line for line in source.splitlines() if line.startswith((
    "static BOOL IPURRequestCacheEnabled", "static NSArray *IPURCachedActive",
    "static id IPURCachedSystem", "static NSValue *IPURCachedScreenSize",
    "static id IPURCachedForeground", "static int IPURCachedForegroundPID",
    "static NSMutableDictionary<NSNumber *, NSNumber *> *IPURHostedOwnerByPID",
    "static NSSet<NSNumber *> *IPURHostedOwnerCandidatePIDs", "static NSTimeInterval IPURHostedOwner",
    "static NSString *IPURForegroundDiagnosticText", "static NSUInteger const IPURHostedProof",
    "static NSTimeInterval const IPURHostedProof")))
program = r'''
#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <objc/message.h>
#import <math.h>
typedef long long (*IPURMsgSendLongLong)(id, SEL);
static id currentDisplay;
@interface XCUIScreen : NSObject
+ (id)mainScreen;
@property long long displayID;
@end
@implementation XCUIScreen
+ (id)mainScreen { return currentDisplay; }
@end
typedef id (*IPURMsgSendHitTestSnapshot)(id, SEL, id, CGPoint, NSError **);
@interface IPURBridge : NSObject
+ (NSArray *)activeApplicationElements;
+ (id)systemApplicationElement;
+ (id)axClient;
+ (id)requestSnapshotForElement:(id)element maxDepth:(NSInteger)depth maxNodes:(NSInteger)nodes error:(NSString **)error;
+ (int)pidForAXElement:(id)element;
+ (NSString *)bundleIDForPID:(int)pid fresh:(BOOL)fresh;
+ (void)setRequestCacheEnabled:(BOOL)enabled;
+ (void)invalidateRequestCache;
+ (void)forgetHostedOwners;
+ (NSString *)lastForegroundDiagnostic;
+ (id)foregroundApplicationElementWithProbe:(CGPoint (^)(void))probe pid:(int *)pid;
@end
static NSArray *active;
static NSArray<NSNumber *> *hits;
static id client;
static id systemRoot;
static NSInteger calls, probes, checks;
static BOOL hitErrors, hitThrows, landscape, rotateDuringRetry;
static NSDictionary *snapshots;
static NSInteger snapshotCalls;
static BOOL slowSnapshot;
static NSString *snapshotError;
static NSNumber *hitIdentity;
// A foldable: the screen's centre, and the rectangle the hit test answers in.
static CGPoint foldCenter;
static CGSize foldAnswers;
@interface HitClient : NSObject
- (id)accessibilityElementForElementAtPoint:(CGPoint)point error:(NSError **)error;
- (id)hitTestElement:(id)unused withPoint:(CGPoint)point error:(NSError **)error;
@end
@implementation HitClient
// Model the real iOS stub independently: it must never be selected.
- (id)accessibilityElementForElementAtPoint:(CGPoint)point error:(NSError **)error { abort(); }
- (id)hitTestElement:(id)unused withPoint:(CGPoint)point error:(NSError **)error {
  if (unused != nil) abort();
  NSInteger index = calls++;
  if (hitThrows) @throw [NSException exceptionWithName:@"synthetic" reason:nil userInfo:nil];
  if (hitErrors && error) *error = [NSError errorWithDomain:@"synthetic" code:1 userInfo:nil];
  if (point.x <= 0 || point.y <= 0) abort();
  if (foldCenter.x > 0) {
    if (point.x >= foldCenter.x * 2 || point.y >= foldCenter.y * 2) abort();
    if (point.x >= foldAnswers.width || point.y >= foldAnswers.height) return nil;
    return @{@"pid":index < hits.count ? hits[index] : hits.lastObject};
  }
  if (landscape) {
    if (index < 9) {
      if (point.x >= 874 || point.y >= 402) abort();
    } else if (point.x >= 402 || point.y >= 874) abort();
  } else if (point.x >= 390 || point.y >= 844) abort();
  int pid = index < hits.count ? hits[index].intValue : hits.lastObject.intValue;
  return pid > 0 ? (hitIdentity ? @{@"pid":@(pid), @"identity":hitIdentity} : @{@"pid":@(pid)}) : nil;
}
@end
'''
program += block(source, "static BOOL IPURPointHitTestAvailable(id client)")
program += r'''
@interface MacOnly : NSObject
- (id)accessibilityElementForElementAtPoint:(CGPoint)point error:(NSError **)error;
@end
@implementation MacOnly
- (id)accessibilityElementForElementAtPoint:(CGPoint)point error:(NSError **)error { abort(); }
@end
@interface WrongPointABI : NSObject
- (id)hitTestElement:(id)unused withPoint:(id)point error:(NSError **)error;
@end
@implementation WrongPointABI
- (id)hitTestElement:(id)unused withPoint:(id)point error:(NSError **)error { abort(); }
@end
'''
program += block(source, "static unsigned long long IPURMainDisplayID(void)\n{") + "\n"
program += cache + "\n"
program += block(source, "static id IPURKVC(id snapshot, NSString *key)\n{") + "\n"
program += (ROOT / "runner/IPhoneUseRunner/IPhoneUseRunnerUITests/IPURGeometry.h").read_text().replace("#pragma once", "") + "\n"
program += block(source, "static CGSize IPURSnapshotFrameSize(id snapshot)\n{") + "\n"
program += block(source, "static NSDictionary *IPURHostedHitOwners(") + "\n"
program += block(source, "static BOOL IPURUseRequestCache(void)")
program += r'''
@implementation IPURBridge
+ (NSArray *)activeApplicationElements { return active; }
+ (id)systemApplicationElement { return systemRoot; }
+ (id)axClient { return client; }
+ (id)requestSnapshotForElement:(id)element maxDepth:(NSInteger)depth maxNodes:(NSInteger)nodes error:(NSString **)error {
  snapshotCalls++; if (slowSnapshot) [NSThread sleepForTimeInterval:2.6];
  id snapshot = snapshots[element[@"pid"]];
  if (snapshot == nil && error != NULL) *error = snapshotError;
  return snapshot;
}
+ (int)pidForAXElement:(id)element { return [element[@"pid"] intValue]; }
+ (NSString *)bundleIDForPID:(int)pid fresh:(BOOL)fresh { return pid == 701 ? @"com.apple.CoreAuthUI" : nil; }
'''
program += methods + "\n@end\n"
program += r'''
static id root(int pid) { return @{@"pid":@(pid)}; }
static void reset(NSArray *roots, NSArray *owners) {
  [IPURBridge setRequestCacheEnabled:NO];
  [IPURBridge forgetHostedOwners];
  landscape=NO; rotateDuringRetry=NO; foldCenter=CGPointZero;
  active=roots; hits=owners; client=[HitClient new]; systemRoot=root(1);
  calls=0;probes=0;hitErrors=NO;hitThrows=NO;slowSnapshot=NO;snapshotError=nil;hitIdentity=nil;snapshotCalls=0;
  NSMutableDictionary *trees=[NSMutableDictionary dictionary];
  for (id element in [roots arrayByAddingObject:systemRoot]) trees[element[@"pid"]]=@{@"accessibilityElement":element,@"children":@[]};
  snapshots=trees;
}
static void check(BOOL condition, NSString *message) {
  checks++;
  if (!condition) { NSLog(@"foreground selection failed: %@",message); exit(1); }
}
static void expect(int wanted, NSInteger bound) {
  int pid=999;
  id chosen=[IPURBridge foregroundApplicationElementWithProbe:^CGPoint{
    probes++;
    if (foldCenter.x > 0) return rotateDuringRetry && probes > 1 ? CGPointMake(1,1) : foldCenter;
    if (landscape && !(rotateDuringRetry && probes > 1)) return CGPointMake(437,201);
    return CGPointMake(195,422);
  } pid:&pid];
  check(pid == wanted, [NSString stringWithFormat:@"wanted %d got %d",wanted,pid]);
  check((wanted > 0) == (chosen != nil), @"root and PID agree");
  if (chosen) check([IPURBridge pidForAXElement:chosen] == pid, @"root belongs to chosen PID");
  check(calls <= bound, @"hit calls bounded");
}
int main(void) { @autoreleasepool {
  XCUIScreen *screen = [XCUIScreen new];
  screen.displayID = 41; currentDisplay = screen;
  check(IPURMainDisplayID() == 41, @"initial display");
  screen.displayID = 52;
  check(IPURMainDisplayID() == 52, @"display changes without process restart");
  currentDisplay = [NSObject new];
  check(IPURMainDisplayID() == 0, @"missing selector never reuses a stale display");
  reset(@[root(42)],@[@42,@42,@0,@0,@0,@42,@0,@0,@42]);expect(0,9);
  check([[IPURBridge lastForegroundDiagnostic] containsString:@"grid:390x844:AA./AA./..."],@"four clipped hits remain unproven");
  // Only the x=0.4 column is within the portrait width at 874 x 402.
  NSArray *clipped = @[@0,@42,@0,@0,@42,@0,@0,@0,@42];
  reset(@[root(42)],clipped);landscape=YES;expect(42,14);
  check(calls==14 && probes==2,@"stop at five matches and recheck geometry");
  reset(@[root(42)],[clipped arrayByAddingObject:@0]);landscape=YES;expect(0,14);
  check(calls==14 && [[IPURBridge lastForegroundDiagnostic] containsString:@"portrait_retry:0/5(no_majority)"],@"stop once five votes are impossible");
  reset(@[root(42)],clipped);landscape=YES;rotateDuringRetry=YES;expect(0,14);
  check([[IPURBridge lastForegroundDiagnostic] containsString:@"portrait_retry:5/5(geometry_changed)"],@"rotation discards a majority");
  reset(@[root(42)],[clipped arrayByAddingObjectsFromArray:@[@0,@42,@0,@42,@0,@42,@0,@42,@42]]);
  landscape=YES;expect(42,18);check(calls==18,@"a last-probe majority still counts");
  reset(@[root(42)],@[@0,@42,@0,@0,@42,@0,@0,@42,@0]);landscape=YES;expect(0,9);
  check([[IPURBridge lastForegroundDiagnostic] containsString:@"portrait_retry:skipped(pattern)"],@"misplaced misses never trigger a retry");
  reset(@[root(77)],clipped);landscape=YES;expect(0,9);
  check([[IPURBridge lastForegroundDiagnostic] containsString:@"portrait_retry:skipped(hosted)"],@"unknown hosted PID is not an active candidate");
  // iPhone Duo, inner display open: only points inside the 466x678 cover rectangle are answered.
  id (^framed)(int, CGFloat, CGFloat) = ^id(int pid, CGFloat w, CGFloat h) {
    CGRect frame = CGRectMake(0,0,w,h);
    return @{@"accessibilityElement":root(pid),@"children":@[],
             @"frame":[NSValue valueWithBytes:&frame objCType:@encode(CGRect)]};
  };
  void (^fold)(CGFloat, CGFloat, NSArray *) = ^(CGFloat w, CGFloat h, NSArray *owners) {
    reset(@[root(42)],owners);foldCenter=CGPointMake(w/2,h/2);foldAnswers=CGSizeMake(466,678);
    snapshots=@{@42:framed(42,w,h),@1:framed(1,466,678)};
  };
  fold(669,951,@[@42]);expect(42,14);check(calls==14,@"portrait: 4 of 9, then five in the answering rectangle");
  fold(951,669,@[@42]);expect(42,14);check(calls==14,@"landscape: 3 of 9, then five in the answering rectangle");
  fold(951,669,@[@42]);snapshots=@{@42:framed(42,951,669),@1:framed(1,678,466)};expect(42,14);
  fold(669,951,@[@42]);snapshots=@{@42:framed(42,669,951),@1:framed(1,669,951)};expect(0,9);
  check([[IPURBridge lastForegroundDiagnostic] containsString:@"clip_retry:skipped(no_matching_root)"],@"no root of that size: still unproven");
  fold(669,951,@[@42]);snapshots=@{@42:framed(42,669,951),@1:framed(1,300,300)};expect(0,9);
  fold(669,951,@[@42,@42,@42,@42,@42,@42,@42,@42,@42,@77]);expect(0,14);
  check([[IPURBridge lastForegroundDiagnostic] containsString:@"clip_retry:466x678:0/5(no_majority)"],@"another owner in the retry is no proof");
  fold(669,951,@[@42,@77]);expect(0,9);
  check(![[IPURBridge lastForegroundDiagnostic] containsString:@"clip_retry"],@"two owners never trigger a retry");
  fold(669,951,@[@77]);expect(0,9);
  fold(669,951,@[@42]);rotateDuringRetry=YES;expect(0,14);
  check([[IPURBridge lastForegroundDiagnostic] containsString:@"(geometry_changed)"],@"folding during the retry discards it");
  reset(@[root(42)],@[@42,@42,@42]);expect(42,3);check(calls==3,@"sole app is proven at three points");
  reset(@[root(77),root(42)],@[@77,@42,@42,@42,@42,@42,@42,@42,@42]);expect(42,9);
  reset(@[root(42),root(77)],@[@77,@42,@42,@42,@42,@42,@42,@42,@42]);expect(42,9);
  reset(@[root(77)],@[@42,@42,@42,@42,@42,@42,@42,@42,@42]);expect(0,9);
  reset(@[root(42)],@[@81,@82,@83,@84,@701,@701,@701,@701,@701]);expect(0,9);check([[IPURBridge lastForegroundDiagnostic] containsString:@"701=com.apple.CoreAuthUI"],@"the refusal names iOS's auth sheet even behind four other hosted processes");
  reset(@[root(77),root(1)],@[@1,@1,@1]);expect(1,3);
  reset(@[root(42),root(43)],@[@42,@43,@42,@43,@42,@43,@42,@43,@0]);expect(0,9);
  reset(@[root(42)],@[@0,@0,@0,@0,@0,@0,@0,@0,@0]);expect(0,9);
  reset(@[root(42)],@[@42]);client=[NSObject new];expect(0,0);
  reset(@[root(42)],@[@42]);client=[MacOnly new];expect(0,0);
  reset(@[root(42)],@[@42]);client=[WrongPointABI new];expect(0,0);
  reset(@[root(42)],@[@42]);hitErrors=YES;expect(0,9);
  reset(@[root(42)],@[@42]);hitThrows=YES;expect(0,9);
  reset(@[root(42)],@[@88,@42,@88,@42,@88,@42,@88,@42,@88]);expect(0,9);
  reset(@[root(42)],@[@42,@0,@0,@0,@0,@0,@0,@0,@0]);expect(0,9);
  reset(@[],@[@1,@1,@1]);expect(1,3);
  reset(@[],@[@0]);systemRoot=nil;expect(0,0);check(probes==0,@"no candidate never probes geometry");
  id leaf=@{@"accessibilityElement":root(88),@"children":@[]};
  id hosted=@{@"accessibilityElement":root(42),@"children":@[leaf]};
  id system=@{@"accessibilityElement":root(1),@"children":@[]};
  reset(@[root(42)],@[@88]);snapshots=@{@42:hosted,@1:system};expect(42,9);
  check(snapshotCalls==2,@"hosted hit requires all candidate roots");
  reset(@[root(42)],@[@88,@42,@88,@0,@88,@42,@0,@0,@0]);snapshots=@{@42:hosted,@1:system};expect(42,9);
  reset(@[root(42)],@[@88]);snapshots=@{@42:hosted,@1:@{@"accessibilityElement":root(1),@"children":@[leaf]}};expect(0,9);
  reset(@[root(42)],@[@88]);snapshots=@{@42:hosted};expect(0,9);
  reset(@[root(42)],@[@88]);snapshots=@{@42:@{@"accessibilityElement":root(77),@"children":@[leaf]},@1:system};expect(0,9);
  reset(@[root(42)],@[@88]);hitIdentity=@1;snapshots=@{@42:hosted,@1:system};expect(0,9);
  reset(@[root(42),root(43),root(44),root(45)],@[@88]);expect(0,9);check(snapshotCalls==0,@"candidate bound refuses without snapshots");
  NSMutableArray *wide=[NSMutableArray array];for(int i=0;i<512;i++)[wide addObject:leaf];
  // The owner's own tree may be wide, large or deep: the hit found in it is the evidence.
  reset(@[root(42)],@[@88]);snapshots=@{@42:@{@"accessibilityElement":root(42),@"children":wide},@1:system};expect(42,9);
  NSMutableArray *branch=[NSMutableArray array];for(int i=0;i<300;i++)[branch addObject:leaf];
  id branchNode=@{@"accessibilityElement":root(88),@"children":branch};
  reset(@[root(42)],@[@88]);snapshots=@{@42:@{@"accessibilityElement":root(42),@"children":@[branchNode,branchNode]},@1:system};expect(42,9);
  // A truncated other candidate could hide the same host element: no credit.
  reset(@[root(42)],@[@88]);snapshots=@{@42:hosted,@1:@{@"accessibilityElement":root(1),@"children":wide}};expect(0,9);
  check([[IPURBridge lastForegroundDiagnostic] containsString:@"1:"] && [[IPURBridge lastForegroundDiagnostic] containsString:@"cut:wide"],@"refusal names the truncated candidate");
  // Past the node budget the hit is never reached: no credit, and it says so.
  NSMutableArray *filler=[NSMutableArray array];for(int i=0;i<5000;i++)[filler addObject:@{@"accessibilityElement":root(42),@"children":@[]}];
  reset(@[root(42)],@[@88]);snapshots=@{@42:@{@"accessibilityElement":root(42),@"children":@[leaf,@{@"accessibilityElement":root(42),@"children":filler}]},@1:system};expect(0,9);
  check([[IPURBridge lastForegroundDiagnostic] containsString:@"cut:nodes"],@"node budget is reported");
  reset(@[root(42)],@[@88]);snapshots=@{@42:@{@"accessibilityElement":root(42)},@1:system};expect(0,9);
  id deep=leaf;for(int i=0;i<40;i++)deep=@{@"accessibilityElement":root(42),@"children":@[deep]};
  reset(@[root(42)],@[@88]);snapshots=@{@42:deep,@1:system};expect(42,9);
  id deepSystem=@{@"accessibilityElement":root(1),@"children":@[]};for(int i=0;i<60;i++)deepSystem=@{@"accessibilityElement":root(1),@"children":@[deepSystem]};
  reset(@[root(42)],@[@88]);snapshots=@{@42:hosted,@1:deepSystem};expect(0,9);check([[IPURBridge lastForegroundDiagnostic] containsString:@"cut:depth"],@"depth cut is reported");
  // The deepest returned level reads as childless even when it is not.
  id edgeSystem=@{@"accessibilityElement":root(1),@"children":@[]};for(int i=0;i<55;i++)edgeSystem=@{@"accessibilityElement":root(1),@"children":@[edgeSystem]};
  reset(@[root(42)],@[@88]);snapshots=@{@42:hosted,@1:edgeSystem};expect(0,9);check([[IPURBridge lastForegroundDiagnostic] containsString:@"cut:depth"],@"leaf on the deepest level is a depth cut");
  id shallowSystem=@{@"accessibilityElement":root(1),@"children":@[]};for(int i=0;i<54;i++)shallowSystem=@{@"accessibilityElement":root(1),@"children":@[shallowSystem]};
  reset(@[root(42)],@[@88]);snapshots=@{@42:hosted,@1:shallowSystem};expect(42,9);
  // A refused deep request retries shallower; an IPC timeout does not.
  reset(@[root(42)],@[@88]);snapshots=@{@42:hosted};snapshotError=@"AX error: depth refused";expect(0,9);check(snapshotCalls==4,@"depth refusal tries every rung");
  reset(@[root(42)],@[@88]);snapshots=@{@42:hosted};snapshotError=@"Error kAXErrorIPCTimeout";expect(0,9);check(snapshotCalls==2,@"IPC timeout stops the rungs");
  reset(@[root(42)],@[@88]);snapshots=@{};slowSnapshot=YES;snapshotError=@"AX error: depth refused";expect(0,9);check(snapshotCalls==1,@"expired deadline stops the rungs");
  // A proven hosted pid is remembered across requests: no new scans.
  reset(@[root(42)],@[@88]);snapshots=@{@42:hosted,@1:system};expect(42,9);check(snapshotCalls==2,@"first hosted proof scans");
  snapshots=@{};calls=0;expect(42,9);check(snapshotCalls==2,@"remembered hosted owner needs no scan");
  check([IPURBridge lastForegroundDiagnostic]==nil,@"proven read leaves no diagnostic");
  // A pid can be reused once its process ends: the memory does not outlive a
  // change in the active apps, nor its time limit.
  active=@[root(42),root(43)];calls=0;expect(0,9);check(snapshotCalls>2,@"new active app drops the remembered owner, then proof runs");
  reset(@[root(42)],@[@88]);snapshots=@{@42:hosted,@1:system};expect(42,9);
  IPURHostedOwnerSeconds=0;[NSThread sleepForTimeInterval:0.01];snapshots=@{};calls=0;expect(0,9);check(snapshotCalls>2,@"stale remembered owner is not trusted");
  IPURHostedOwnerSeconds=60;
  reset(@[root(42)],@[@88]);snapshots=@{@42:hosted,@1:system};expect(42,9);
  snapshots=@{};calls=0;expect(42,9);check(snapshotCalls==2,@"remembered owner still works within its limit");
  // A direct pick of another app set still drops the memory.
  active=@[root(43)];hits=@[@43];calls=0;expect(43,3);
  active=@[root(42)];hits=@[@88];calls=0;expect(0,9);check(snapshotCalls>2,@"app switch in between drops the remembered owner");
  // A new proof keeps only the pids it verified.
  reset(@[root(42)],@[@88]);snapshots=@{@42:hosted,@1:system};expect(42,9);
  id leaf89=@{@"accessibilityElement":root(89),@"children":@[]};
  hits=@[@89];snapshots=@{@42:@{@"accessibilityElement":root(42),@"children":@[leaf89]},@1:system};calls=0;expect(42,9);
  hits=@[@88];snapshots=@{};calls=0;NSInteger before=snapshotCalls;expect(0,9);check(snapshotCalls>before,@"an older pid is not renewed by a later proof");
  active=@[root(77)];calls=0;expect(0,9);check([[IPURBridge lastForegroundDiagnostic] containsString:@"hosted"],@"remembered owner absent: unproven, explained");
  reset(@[root(42)],@[@88]);slowSnapshot=YES;snapshots=@{@42:hosted,@1:system};expect(0,9);check(snapshotCalls==1,@"expired proof budget stops further snapshots");
  reset(@[root(42)],@[@42]);[IPURBridge setRequestCacheEnabled:YES];
  expect(42,3);expect(42,3);check(calls==3 && probes==1,@"one command reuses proven foreground");
  active=@[root(77)];hits=@[@77,@77,@77,@77,@77,@77,@77,@77,@77];
  [IPURBridge invalidateRequestCache];expect(77,6);check(calls==6 && probes==2,@"mutation invalidates selection");
  [IPURBridge setRequestCacheEnabled:NO];expect(77,9);check(calls==9,@"command boundary forgets selection");
  printf("native foreground selection: %ld checks passed (synthetic AX, no UI)\n",(long)checks);
} return 0; }
'''
with tempfile.TemporaryDirectory(prefix="ipu-native-foreground-") as work:
    path = Path(work)
    (path / "probe.m").write_text(program)
    subprocess.run(["xcrun","clang","-fobjc-arc","-fblocks","-framework","Foundation",
                    "-framework","CoreGraphics",str(path/"probe.m"),"-o",str(path/"probe")],check=True)
    subprocess.run([str(path/"probe")],check=True)
