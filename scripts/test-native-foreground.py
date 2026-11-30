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
    "+ (nullable id)foregroundApplicationElementWithProbe:(CGPoint"])
cache = "\n".join(line for line in source.splitlines() if line.startswith((
    "static BOOL IPURRequestCacheEnabled", "static NSArray *IPURCachedActive",
    "static id IPURCachedSystem", "static NSValue *IPURCachedScreenSize",
    "static id IPURCachedForeground", "static int IPURCachedForegroundPID")))
program = r'''
#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <objc/message.h>
#import <math.h>
typedef id (*IPURMsgSendHitTestSnapshot)(id, SEL, id, CGPoint, NSError **);
@interface IPURBridge : NSObject
+ (NSArray *)activeApplicationElements;
+ (id)systemApplicationElement;
+ (id)axClient;
+ (int)pidForAXElement:(id)element;
+ (void)setRequestCacheEnabled:(BOOL)enabled;
+ (void)invalidateRequestCache;
+ (id)foregroundApplicationElementWithProbe:(CGPoint (^)(void))probe pid:(int *)pid;
@end
static NSArray *active;
static NSArray<NSNumber *> *hits;
static id client;
static id systemRoot;
static NSInteger calls, probes, checks;
static BOOL hitErrors, hitThrows;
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
  if (point.x <= 0 || point.y <= 0 || point.x >= 390 || point.y >= 844) abort();
  int pid = index < hits.count ? hits[index].intValue : hits.lastObject.intValue;
  return pid > 0 ? @{@"pid":@(pid)} : nil;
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
program += cache + "\n" + block(source, "static BOOL IPURUseRequestCache(void)")
program += r'''
@implementation IPURBridge
+ (NSArray *)activeApplicationElements { return active; }
+ (id)systemApplicationElement { return systemRoot; }
+ (id)axClient { return client; }
+ (int)pidForAXElement:(id)element { return [element[@"pid"] intValue]; }
'''
program += methods + "\n@end\n"
program += r'''
static id root(int pid) { return @{@"pid":@(pid)}; }
static void reset(NSArray *roots, NSArray *owners) {
  [IPURBridge setRequestCacheEnabled:NO];
  active=roots; hits=owners; client=[HitClient new]; systemRoot=root(1);
  calls=0;probes=0;hitErrors=NO;hitThrows=NO;
}
static void check(BOOL condition, NSString *message) {
  checks++;
  if (!condition) { NSLog(@"foreground selection failed: %@",message); exit(1); }
}
static void expect(int wanted, NSInteger bound) {
  int pid=999;
  id chosen=[IPURBridge foregroundApplicationElementWithProbe:^CGPoint{
    probes++; return CGPointMake(195,422);
  } pid:&pid];
  check(pid == wanted, [NSString stringWithFormat:@"wanted %d got %d",wanted,pid]);
  check((wanted > 0) == (chosen != nil), @"root and PID agree");
  if (chosen) check([IPURBridge pidForAXElement:chosen] == pid, @"root belongs to chosen PID");
  check(calls <= bound, @"hit calls bounded");
}
int main(void) { @autoreleasepool {
  reset(@[root(42)],@[@42,@42,@42]);expect(42,3);check(calls==3,@"sole app is proven at three points");
  reset(@[root(77),root(42)],@[@77,@42,@42,@42,@42,@42,@42,@42,@42]);expect(42,9);
  reset(@[root(42),root(77)],@[@77,@42,@42,@42,@42,@42,@42,@42,@42]);expect(42,9);
  reset(@[root(77)],@[@42,@42,@42,@42,@42,@42,@42,@42,@42]);expect(0,9);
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
