// IPURBridge — the private-XCTest surface of the iphone-use native runner.
//
// Portions derived from callstack/agent-device (MIT License, Copyright (c) 2026 Callstack):
// RunnerAXSnapshotBridge.m (reduced-attribute XCAXClient snapshot, depth ladder, frontier
// re-rooting), RunnerSynthesizedGesture.m / RunnerSynthesizedTextEntry.m /
// RunnerXCTestEventBridge.m (XCSynthesizedEventRecord + XCPointerEventPath synthesis) and
// RunnerTests+Lifecycle.swift (_performWithInteractionOptions:block: quiescence skip bits).
// See runner/README.md for the full attribution and license text.

#import "IPURBridge.h"
#import "IPURGeometry.h"
#import "IPURImageCodec.h"

#import <ImageIO/ImageIO.h>
#import <dlfcn.h>
#import <stdatomic.h>
#import <mach/mach.h>
#import <math.h>
#import <objc/message.h>
#import <objc/runtime.h>

NSString *const IPURTreeOkKey = @"ok";
NSString *const IPURTreeRootKey = @"root";
NSString *const IPURTreeErrorKey = @"error";
NSString *const IPURTreeNodeCountKey = @"nodeCount";
NSString *const IPURTreeDepthKey = @"depth";
NSString *const IPURTreeTruncatedKey = @"truncated";
NSString *const IPURTreeTimedOutKey = @"timedOut";
NSString *const IPURTreeBudgetExhaustedKey = @"budgetExhausted";
NSString *const IPURTreeExtensionCallsKey = @"extensionCalls";
NSString *const IPURNodeAXElementKey = @"__axElement";

static NSString *const IPURSpringBoardBundleID = @"com.apple.springboard";

// Deep trees (React Native feeds) make the AX server reject a bulk request with
// kAXErrorIllegalArgument once the depth crosses a content-dependent limit; a shallower retry
// succeeds. Same rungs agent-device ships.
static NSInteger const IPURDepthLadder[] = {56, 40, 24, 12};

typedef id (*IPURMsgSendObject)(id, SEL);
typedef int (*IPURMsgSendInt)(id, SEL);
typedef long long (*IPURMsgSendLongLong)(id, SEL);
typedef id (*IPURMsgSendObjectInt)(id, SEL, int);
typedef id (*IPURMsgSendSnapshotRequest)(id, SEL, id, id, id, NSError **);
typedef id (*IPURMsgSendMapAttributes)(id, SEL, id, BOOL);
typedef void (*IPURMsgSendPerformWithOptions)(id, SEL, unsigned int, void (^)(void));
typedef id (*IPURMsgSendInitRecordDisplay)(id, SEL, NSString *, unsigned long long, long long);
typedef id (*IPURMsgSendInitRecordOrientation)(id, SEL, NSString *, long long);
typedef id (*IPURMsgSendInitRecordName)(id, SEL, NSString *);
typedef void (*IPURMsgSendSetLongLong)(id, SEL, long long);
typedef id (*IPURMsgSendInitPath)(id, SEL, CGPoint, double);
typedef void (*IPURMsgSendPathMove)(id, SEL, CGPoint, double);
typedef void (*IPURMsgSendPathOffset)(id, SEL, double);
typedef void (*IPURMsgSendAddPath)(id, SEL, id);
typedef BOOL (*IPURMsgSendSynthesize)(id, SEL, NSError **);
typedef void (*IPURMsgSendTypeText)(id, SEL, NSString *, double, unsigned long long, BOOL);

/// A childless serialized node remembered with its depth relative to the request that produced
/// it. The deepest level of a depth-capped request is where the AX server withheld children.
@interface IPURFrontier : NSObject
@property(nonatomic, strong) id snapshot;
@property(nonatomic, strong) NSMutableDictionary *node;
@property(nonatomic, assign) NSInteger depth;
@end

@implementation IPURFrontier
@end

typedef struct {
  NSInteger nodeCount;
  NSInteger maxNodes;
  BOOL truncated;
  BOOL includeElements;
} IPURWalk;

typedef id (*IPURMsgSendHitTestSnapshot)(id, SEL, id, CGPoint, NSError **);
static BOOL IPURPointHitTestAvailable(id client)
{
  @try {
    SEL selector = NSSelectorFromString(@"hitTestElement:withPoint:error:");
    if (![client respondsToSelector:selector]) return NO;
    NSMethodSignature *signature = [client methodSignatureForSelector:selector];
    return signature.numberOfArguments == 5 && signature.methodReturnType[0] == '@'
      && [signature getArgumentTypeAtIndex:2][0] == '@'
      && strcmp([signature getArgumentTypeAtIndex:3], @encode(CGPoint)) == 0
      && [signature getArgumentTypeAtIndex:4][0] == '^';
  } @catch (__unused NSException *exception) { return NO; }
}

// A WebKit hit can belong to a hosted process absent from activeApplications
// (Safari's or a WeChat mini program's WebContent). Credit it to an app only
// when its exact AX identity occurs in that app's snapshot and every other
// candidate snapshot was read completely without it. The owner's own tree may
// be cut short (a mini-program page easily passes 512 nodes or depth 40): the
// hit found inside it is positive evidence. A truncated *other* tree could
// hide the same element, so it blocks every credit.
static NSUInteger const IPURHostedProofMaxNodes = 4096;
static NSTimeInterval const IPURHostedProofSeconds = 2.5;
static id IPURKVC(id snapshot, NSString *key);
/// snapshotForRoot returns a snapshot and writes the depth it was requested
/// with; nodes at that depth may have withheld children. It must not start a
/// request once the shared deadline has passed.
static NSDictionary *IPURHostedHitOwners(NSDictionary *candidates, NSArray *hits,
                                        id (^snapshotForRoot)(id root, NSTimeInterval deadline, NSInteger *depth),
                                        NSMutableString *diagnostic)
{
  if (candidates.count > 4) { [diagnostic appendString:@" hosted:too_many_candidates"]; return nil; }
  NSTimeInterval deadline = NSProcessInfo.processInfo.systemUptime + IPURHostedProofSeconds;
  NSMutableDictionary *membersByPID = [NSMutableDictionary dictionary];
  NSMutableSet *complete = [NSMutableSet set];
  for (NSNumber *candidatePID in candidates) {
    if (NSProcessInfo.processInfo.systemUptime >= deadline) {
      [diagnostic appendFormat:@" %@:not_read(deadline)", candidatePID]; continue;
    }
    NSInteger depthLimit = 0;
    id snapshot = snapshotForRoot(candidates[candidatePID], deadline, &depthLimit);
    if (snapshot == nil) { [diagnostic appendFormat:@" %@:no_snapshot", candidatePID]; continue; }
    if ([IPURBridge pidForAXElement:IPURKVC(snapshot, @"accessibilityElement")] != candidatePID.intValue) {
      [diagnostic appendFormat:@" %@:root_pid_mismatch", candidatePID]; continue;
    }
    NSMutableArray *pending = [NSMutableArray arrayWithObject:@[snapshot, @0]];
    NSMutableSet *members = [NSMutableSet set];
    NSUInteger count = 0;
    NSString *cut = nil;
    while (pending.count > 0) {
      if (count >= IPURHostedProofMaxNodes) { cut = @"nodes"; break; }
      if (NSProcessInfo.processInfo.systemUptime >= deadline) { cut = @"deadline"; break; }
      count++;
      NSArray *entry = pending.lastObject; [pending removeLastObject];
      id node = entry[0]; NSUInteger depth = [entry[1] unsignedIntegerValue];
      id ax = IPURKVC(node, @"accessibilityElement");
      if (ax != nil) [members addObject:ax];
      id children = IPURKVC(node, @"children");
      if (![children isKindOfClass:NSArray.class]) { cut = cut ?: @"children_unreadable"; continue; }
      // The AX server stops at the requested depth and may cap wide lists. A
      // node on the deepest level reads as childless even when it is not.
      if (depthLimit > 0 && (NSInteger)depth + 1 >= depthLimit) { cut = cut ?: @"depth"; continue; }
      if ([children count] == 0) continue;
      if ([children count] >= 512) cut = cut ?: @"wide";
      for (id child in children) [pending addObject:@[child, @(depth + 1)]];
    }
    membersByPID[candidatePID] = members;
    if (cut == nil) [complete addObject:candidatePID];
    [diagnostic appendFormat:@" %@:%lu%@", candidatePID, (unsigned long)count,
      cut ? [@" cut:" stringByAppendingString:cut] : @" complete"];
  }
  NSMutableDictionary *owners = [NSMutableDictionary dictionary];
  NSUInteger unowned = 0;
  for (id hit in hits) {
    if (hit == NSNull.null) continue;
    NSNumber *owner = nil; BOOL ambiguous = NO;
    for (NSNumber *candidatePID in membersByPID) {
      if ([membersByPID[candidatePID] containsObject:hit]) {
        if (owner != nil) { ambiguous = YES; break; }
        owner = candidatePID;
      }
    }
    if (owner == nil || ambiguous) { unowned++; continue; }
    BOOL othersComplete = YES;
    for (NSNumber *candidatePID in candidates) {
      if (![candidatePID isEqual:owner] && ![complete containsObject:candidatePID]) othersComplete = NO;
    }
    if (othersComplete) owners[hit] = owner; else unowned++;
  }
  if (unowned > 0) [diagnostic appendFormat:@" unproven_hits:%lu", (unsigned long)unowned];
  return owners;
}

@implementation IPURBridge

// MARK: - AX timeout configuration

+ (NSDictionary<NSString *, id> *)configureAXTimeout:(double)seconds
{
  if (!isfinite(seconds) || seconds <= 0 || seconds > 30) return @{@"supported": @NO, @"reason": @"invalid_timeout"};
  typedef double (*GetTimeout)(void);
  typedef void (*SetTimeout)(double);
  GetTimeout get = (GetTimeout)dlsym(RTLD_DEFAULT, "_XCTAXIPCTimeout");
  SetTimeout set = (SetTimeout)dlsym(RTLD_DEFAULT, "_XCTSetAXIPCTimeout");
  id client = [self axClient];
  SEL selector = NSSelectorFromString(@"_setAXTimeout:error:");
  if (get == NULL || set == NULL || client == nil || ![client respondsToSelector:selector]) {
    return @{@"supported": @NO, @"reason": @"timeout_api_unavailable"};
  }
  NSMethodSignature *signature = [client methodSignatureForSelector:selector];
  if (signature.numberOfArguments != 4 || strcmp(signature.methodReturnType, @encode(BOOL)) != 0
      || strcmp([signature getArgumentTypeAtIndex:2], @encode(double)) != 0
      || strcmp([signature getArgumentTypeAtIndex:3], "^@") != 0) {
    return @{@"supported": @NO, @"reason": @"timeout_api_signature_unproven"};
  }
  double before = NAN;
  NSError *error = nil;
  BOOL remote = NO;
  @try {
    before = get();
    if (!isfinite(before) || before <= 0) return @{@"supported": @NO, @"reason": @"timeout_state_unproven"};
    remote = ((BOOL (*)(id, SEL, double, NSError **))objc_msgSend)(client, selector, seconds, &error);
    if (!remote) return @{@"supported": @YES, @"remote_acknowledged": @NO, @"client_before": @(before)};
    // The C setter changes the client Future wrapper as well as sending the
    // server setting. Its void return alone must not be treated as remote ACK.
    set(seconds);
    double after = get();
    return @{@"supported": @YES, @"remote_acknowledged": @YES, @"client_before": @(before),
             @"client_after": isfinite(after) ? @(after) : (id)NSNull.null,
             @"requested": @(seconds), @"client_matches": @((BOOL)(isfinite(after) && fabs(after-seconds)<0.001))};
  } @catch (__unused NSException *exception) {
    return @{@"supported": @YES, @"remote_acknowledged": @(remote), @"reason": @"timeout_configuration_exception"};
  }
}

// MARK: - Small runtime helpers

static id IPURObject(id target, NSString *selectorName)
{
  if (target == nil) return nil;
  SEL selector = NSSelectorFromString(selectorName);
  if (![target respondsToSelector:selector]) return nil;
  return ((IPURMsgSendObject)objc_msgSend)(target, selector);
}

static int IPURInt(id target, NSString *selectorName)
{
  if (target == nil) return 0;
  SEL selector = NSSelectorFromString(selectorName);
  if (![target respondsToSelector:selector]) return 0;
  // processIdentifier / processID return pid_t (int32): read them through an int-returning
  // cast so the upper half of x0 is never trusted.
  NSMethodSignature *signature = [target methodSignatureForSelector:selector];
  const char *returnType = signature.methodReturnType;
  if (returnType != NULL && strcmp(returnType, @encode(int)) == 0) {
    return ((IPURMsgSendInt)objc_msgSend)(target, selector);
  }
  return (int)((IPURMsgSendLongLong)objc_msgSend)(target, selector);
}

+ (nullable NSString *)catchException:(void (NS_NOESCAPE ^)(void))block
{
  @try {
    block();
    return nil;
  } @catch (NSException *exception) {
    return [NSString stringWithFormat:@"%@: %@", exception.name ?: @"NSException",
                                      exception.reason ?: @"(no reason)"];
  }
}

// MARK: - Quiescence

static void IPURNoopVoidMethod(Class cls, NSString *selectorName, NSMutableArray<NSString *> *patched)
{
  if (cls == Nil) return;
  Method method = class_getInstanceMethod(cls, NSSelectorFromString(selectorName));
  if (method == NULL) return;
  char returnType[8] = {0};
  method_getReturnType(method, returnType, sizeof(returnType));
  // Only void waits are neutralised; a wait that returns a verdict keeps its implementation.
  if (returnType[0] != 'v') return;
  // Extra arguments (BOOL flags, an activity) are ignored by the block; that is safe for the
  // register-passed scalars and pointers these selectors take.
  IMP noop = imp_implementationWithBlock(^(__unused id receiver) {
  });
  method_setImplementation(method, noop);
  [patched addObject:[NSString stringWithFormat:@"-[%@ %@]", NSStringFromClass(cls), selectorName]];
}

+ (NSArray<NSString *> *)installQuiescenceBypass
{
  static NSArray<NSString *> *installed;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    NSMutableArray<NSString *> *patched = [NSMutableArray array];
    Class process = NSClassFromString(@"XCUIApplicationProcess");
    IPURNoopVoidMethod(process, @"waitForQuiescenceIncludingAnimationsIdle:", patched);
    IPURNoopVoidMethod(process, @"waitForQuiescenceIncludingAnimationsIdle:isPreEvent:", patched);
    IPURNoopVoidMethod(process, @"waitForQuiescenceIncludingAnimationsIdle:usingActivity:isPreEvent:", patched);
    Class axClient = NSClassFromString(@"XCAXClient_iOS");
    IPURNoopVoidMethod(axClient, @"waitForQuiescenceOnAllForegroundApplicationsAsPreEvent:", patched);
    Class application = NSClassFromString(@"XCUIApplication");
    IPURNoopVoidMethod(application, @"_waitForQuiescence", patched);
    IPURNoopVoidMethod(application, @"_waitForQuiescenceAsPreEvent:", patched);
    installed = patched.copy;
  });
  return installed;
}

+ (void)performWithoutQuiescence:(nullable XCUIApplication *)application block:(void (NS_NOESCAPE ^)(void))block
{
  SEL selector = NSSelectorFromString(@"_performWithInteractionOptions:block:");
  if (application == nil || ![application respondsToSelector:selector]) {
    block();
    return;
  }
  // Bit 0 skips the pre-event wait, bit 1 the post-event wait.
  unsigned int options = 1u | 2u;
  ((IPURMsgSendPerformWithOptions)objc_msgSend)(application, selector, options, block);
}

// MARK: - Applications

+ (nullable id)axClient
{
  return IPURObject(XCUIDevice.sharedDevice, @"accessibilityInterface");
}

+ (BOOL)sameAXElement:(id)left other:(id)right
{
  @try {
    int pid = [self pidForAXElement:left];
    return pid > 0 && pid == [self pidForAXElement:right] && [left isEqual:right];
  } @catch (__unused NSException *exception) { return NO; }
}

+ (int)pidForAXElement:(id)element
{
  return IPURInt(element, @"processIdentifier");
}

+ (int)pidForApplication:(XCUIApplication *)application
{
  return IPURInt(application, @"processID");
}

// Request-scoped cache (main thread only): the active-application list and SpringBoard element are
// AX round trips; within one request they are read once until something may have changed them.
static BOOL IPURRequestCacheEnabled = NO;
static NSArray *IPURCachedActive = nil;
static id IPURCachedSystem = nil;
static NSValue *IPURCachedScreenSize = nil;
static id IPURCachedForeground = nil;
static int IPURCachedForegroundPID = 0;
// Across requests: a hosted (WebContent) pid once proven to belong to an app.
// Used only while that app is still an active candidate; a fresh proof runs
// whenever the cached owner does not win the vote on its own. A pid can be
// reused once its process ends, so the memory is dropped when the set of
// active apps changes and goes stale after IPURHostedOwnerSeconds.
static NSMutableDictionary<NSNumber *, NSNumber *> *IPURHostedOwnerByPID = nil;
static NSSet<NSNumber *> *IPURHostedOwnerCandidatePIDs = nil;
static NSTimeInterval IPURHostedOwnerProvenAt = 0;
static NSTimeInterval IPURHostedOwnerSeconds = 60;
static NSString *IPURForegroundDiagnosticText = nil;

+ (void)forgetHostedOwners
{
  IPURHostedOwnerByPID = nil;
  IPURHostedOwnerCandidatePIDs = nil;
  IPURHostedOwnerProvenAt = 0;
  IPURForegroundDiagnosticText = nil;
}

+ (nullable NSString *)lastForegroundDiagnostic
{
  return IPURForegroundDiagnosticText;
}

+ (void)setRequestCacheEnabled:(BOOL)enabled
{
  if (!NSThread.isMainThread) return;
  IPURRequestCacheEnabled = enabled;
  IPURCachedActive = nil;
  IPURCachedSystem = nil;
  IPURCachedScreenSize = nil;
  IPURCachedForeground = nil;
  IPURCachedForegroundPID = 0;
}

+ (void)invalidateRequestCache
{
  if (!NSThread.isMainThread) return;
  IPURCachedActive = nil;
  IPURCachedSystem = nil;
  IPURCachedScreenSize = nil;
  IPURCachedForeground = nil;
  IPURCachedForegroundPID = 0;
}

static BOOL IPURUseRequestCache(void)
{
  return IPURRequestCacheEnabled && NSThread.isMainThread;
}

+ (NSArray *)activeApplicationElements
{
  if (IPURUseRequestCache() && IPURCachedActive != nil) return IPURCachedActive;
  id active = IPURObject([self axClient], @"activeApplications");
  NSArray *result = [active isKindOfClass:NSArray.class] ? active : @[];
  if (IPURUseRequestCache()) IPURCachedActive = result;
  return result;
}

+ (NSArray<NSNumber *> *)activeApplicationPIDs
{
  NSMutableArray<NSNumber *> *pids = [NSMutableArray array];
  for (id element in [self activeApplicationElements]) {
    int pid = [self pidForAXElement:element];
    if (pid > 0) [pids addObject:@(pid)];
  }
  return pids;
}

+ (nullable id)activeApplicationElementForPID:(int)pid
{
  if (pid <= 0) return nil;
  for (id element in [self activeApplicationElements]) {
    if ([self pidForAXElement:element] == pid) return element;
  }
  return nil;
}

+ (nullable id)systemApplicationElement
{
  if (IPURUseRequestCache() && IPURCachedSystem != nil) return IPURCachedSystem;
  id element = IPURObject([self axClient], @"systemApplication");
  if (IPURUseRequestCache()) IPURCachedSystem = element;
  return element;
}

static CGSize IPURSnapshotFrameSize(id snapshot);

+ (nullable id)foregroundApplicationElementWithProbePoint:(CGPoint)probePoint pid:(int *)pid
{
  return [self foregroundApplicationElementWithProbe:^CGPoint { return probePoint; } pid:pid];
}

+ (nullable id)foregroundApplicationElementWithProbe:(CGPoint (NS_NOESCAPE ^)(void))probe pid:(int *)pid
{
  if (pid != NULL) *pid = 0;
  if (IPURUseRequestCache() && IPURCachedForeground != nil) {
    if (pid != NULL) *pid = IPURCachedForegroundPID;
    return IPURCachedForeground;
  }
  IPURForegroundDiagnosticText = nil;
  NSMutableString *diagnostic = [NSMutableString string];
  NSMutableDictionary<NSNumber *, id> *candidates = [NSMutableDictionary dictionary];
  for (id element in [self activeApplicationElements]) {
    int candidatePID = [self pidForAXElement:element];
    if (candidatePID > 0 && candidates[@(candidatePID)] == nil) candidates[@(candidatePID)] = element;
  }
  id system = [self systemApplicationElement];
  int systemPID = [self pidForAXElement:system];
  if (systemPID > 0 && candidates[@(systemPID)] == nil) candidates[@(systemPID)] = system;
  if (candidates.count == 0) { IPURForegroundDiagnosticText = @"no active application"; return nil; }
  // Checked on every read, before any shortcut can pick an app directly, so a
  // remembered hosted pid never survives a change in the active apps.
  NSSet<NSNumber *> *candidatePIDs = [NSSet setWithArray:candidates.allKeys];
  if (IPURHostedOwnerByPID != nil &&
      (![IPURHostedOwnerCandidatePIDs isEqualToSet:candidatePIDs] ||
       NSProcessInfo.processInfo.systemUptime - IPURHostedOwnerProvenAt > IPURHostedOwnerSeconds)) {
    IPURHostedOwnerByPID = nil; IPURHostedOwnerCandidatePIDs = nil; IPURHostedOwnerProvenAt = 0;
  }

  // An active process can be a small PiP, keyboard or status-strip overlay.
  // Even a sole AX candidate is not proof that it owns the visible app.
  id axClient = [self axClient];
  // The similarly named accessibilityElementForElementAtPoint:error: is a
  // macOS-only assertion stub on XCAXClient_iOS. The iOS hit-test wrapper
  // forwards to requestElementAtPoint:reply: and ignores its first object arg.
  SEL hitTest = NSSelectorFromString(@"hitTestElement:withPoint:error:");
  if (!IPURPointHitTestAvailable(axClient)) { IPURForegroundDiagnosticText = @"point hit-test unavailable"; return nil; }
  CGPoint center = probe();
  if (!isfinite(center.x) || !isfinite(center.y) || center.x <= 0 || center.y <= 0) {
    IPURForegroundDiagnosticText = @"no screen geometry"; return nil;
  }
  const CGFloat factors[9][2] = {
    {1, 1}, {.4, .4}, {1.6, 1.6}, {1.6, .4}, {.4, 1.6},
    {1, .4}, {1.6, 1}, {1, 1.6}, {.4, 1}
  };
  NSMutableDictionary<NSNumber *, NSNumber *> *votes = [NSMutableDictionary dictionary];
  id chosen = nil;
  int chosenPID = 0;
  NSMutableArray *hits = [NSMutableArray array];
  for (NSUInteger index = 0; index < 9; index++) {
    CGPoint point = CGPointMake(center.x * factors[index][0], center.y * factors[index][1]);
    id hit = nil;
    NSError *error = nil;
    @try {
      hit = ((IPURMsgSendHitTestSnapshot)objc_msgSend)(axClient, hitTest, nil, point, &error);
    } @catch (__unused NSException *exception) { hit = nil; }
    int hitPID = error == nil ? [self pidForAXElement:hit] : 0;
    [hits addObject:hitPID > 0 ? hit : NSNull.null];
    if (hitPID > 0) votes[@(hitPID)] = @(votes[@(hitPID)].unsignedIntegerValue + 1);
    // Three distributed points agree: the ordinary one-app case needs no
    // remaining probes. Cache only for this command, until invalidation.
    if (index == 2 && hitPID > 0 && votes[@(hitPID)].unsignedIntegerValue == 3 && candidates[@(hitPID)] != nil) {
      chosen = candidates[@(hitPID)]; chosenPID = hitPID; break;
    }
  }
  if (chosen == nil) {
    // Unknown PIDs and missed probes do not become votes for a candidate.
    // Require a strict majority of all nine points; never pick list order.
    for (NSNumber *candidatePID in candidates) {
      if (votes[candidatePID].unsignedIntegerValue >= 5) {
        chosen = candidates[candidatePID]; chosenPID = candidatePID.intValue; break;
      }
    }
  }
  // A landscape screen can still have a portrait AX hit-test space. Only
  // retry when every clipped column missed and the in-bounds hits agree.
  // Require a fresh majority for the same active app, without pooling grids.
  if (chosen == nil && center.x > center.y && hits.count == 9 && votes.count == 1) {
    NSNumber *candidate = votes.allKeys.firstObject;
    BOOL clipped = YES;
    for (NSUInteger i = 0; i < 9 && clipped; i++) {
      BOOL outside = center.x * factors[i][0] >= center.y * 2;
      clipped = outside == (hits[i] == NSNull.null);
    }
    if (!clipped) {
      [diagnostic appendString:@" portrait_retry:skipped(pattern)"];
    } else if (candidates[candidate] == nil) {
      // A hosted PID must still be attributed by the hosted-owner path below.
      [diagnostic appendString:@" portrait_retry:skipped(hosted)"];
    } else {
      NSUInteger matching = 0, tested = 0;
      while (matching < 5 && matching + (9 - tested) >= 5) {
        NSUInteger i = tested++;
        CGPoint point = CGPointMake(center.y * factors[i][0], center.x * factors[i][1]);
        NSError *error = nil;
        id hit = nil;
        @try {
          hit = ((IPURMsgSendHitTestSnapshot)objc_msgSend)(axClient, hitTest, nil, point, &error);
        } @catch (__unused NSException *exception) { hit = nil; }
        if (!error && [self pidForAXElement:hit] == candidate.intValue) matching++;
      }
      if (matching >= 5 && CGPointEqualToPoint(probe(), center)) {
        chosen = candidates[candidate];
        chosenPID = candidate.intValue;
      } else {
        [diagnostic appendFormat:@" portrait_retry:%lu/%lu(%@)", (unsigned long)matching,
          (unsigned long)tested, matching >= 5 ? @"geometry_changed" : @"no_majority"];
      }
    }
  }
  // A foldable (iPhone Duo, issue #447) draws on its inner display while the hit test seems to
  // answer only inside the cover display: every point beyond that rectangle misses, so no app can
  // reach five votes. Retry only when another root really has such a size, the misses are exactly
  // the points outside it and all hits agree on one active app. Require a fresh majority there.
  if (chosen == nil && hits.count == 9 && votes.count == 1 && candidates[votes.allKeys.firstObject] != nil
      && ![diagnostic containsString:@"_majority"] && ![diagnostic containsString:@"geometry_changed"]) {
    NSNumber *candidate = votes.allKeys.firstObject;
    CGSize clip = CGSizeZero;
    NSTimeInterval deadline = NSProcessInfo.processInfo.systemUptime + 1.5;
    for (id element in candidates.allValues) {
      if (NSProcessInfo.processInfo.systemUptime >= deadline) break;
      CGSize root = IPURSnapshotFrameSize([self requestSnapshotForElement:element maxDepth:1 maxNodes:1 error:NULL]);
      for (int turned = 0; turned < 2; turned++) {
        CGSize size = turned ? CGSizeMake(root.height, root.width) : root;
        if (size.width <= 0 || size.width * size.height <= clip.width * clip.height) continue;
        BOOL matches = YES;
        for (NSUInteger i = 0; i < 9 && matches; i++) {
          BOOL outside = center.x * factors[i][0] >= size.width || center.y * factors[i][1] >= size.height;
          matches = outside == (hits[i] == NSNull.null);
        }
        if (matches) clip = size;
      }
    }
    if (clip.width <= 0) {
      [diagnostic appendString:@" clip_retry:skipped(no_matching_root)"];
    } else {
      NSUInteger matching = 0, tested = 0;
      while (matching < 5 && matching + (9 - tested) >= 5) {
        NSUInteger i = tested++;
        CGPoint point = CGPointMake(clip.width / 2 * factors[i][0], clip.height / 2 * factors[i][1]);
        NSError *error = nil;
        id hit = nil;
        @try {
          hit = ((IPURMsgSendHitTestSnapshot)objc_msgSend)(axClient, hitTest, nil, point, &error);
        } @catch (__unused NSException *exception) { hit = nil; }
        if (!error && [self pidForAXElement:hit] == candidate.intValue) matching++;
      }
      if (matching >= 5 && CGPointEqualToPoint(probe(), center)) {
        chosen = candidates[candidate];
        chosenPID = candidate.intValue;
      } else {
        [diagnostic appendFormat:@" clip_retry:%.0fx%.0f:%lu/%lu(%@)", clip.width, clip.height,
          (unsigned long)matching, (unsigned long)tested, matching >= 5 ? @"geometry_changed" : @"no_majority"];
      }
    }
  }
  if (chosen == nil && hits.count == 9) {
    BOOL hasHostedHit = NO;
    for (id hit in hits) if (hit != NSNull.null && candidates[@([self pidForAXElement:hit])] == nil) hasHostedHit = YES;
    if (hasHostedHit && IPURHostedOwnerByPID.count > 0) {
      // A hosted pid proven earlier: count it for its app without a new scan,
      // and only when that app wins outright on these nine probes.
      NSMutableDictionary *cachedVotes = [NSMutableDictionary dictionary];
      for (id hit in hits) {
        if (hit == NSNull.null) continue;
        NSNumber *owner = @([self pidForAXElement:hit]);
        if (candidates[owner] == nil) owner = IPURHostedOwnerByPID[owner];
        if (owner != nil && candidates[owner] != nil) cachedVotes[owner] = @([cachedVotes[owner] unsignedIntegerValue] + 1);
      }
      for (NSNumber *candidatePID in candidates) {
        if ([cachedVotes[candidatePID] unsignedIntegerValue] >= 5) {
          chosen = candidates[candidatePID]; chosenPID = candidatePID.intValue; break;
        }
      }
    }
    if (chosen == nil && hasHostedHit) {
      NSDictionary *owners = IPURHostedHitOwners(candidates, hits, ^id(id root, NSTimeInterval deadline, NSInteger *depth) {
        // Deep web content can make the AX server refuse a deep bulk request,
        // so retry shallower. An IPC timeout is not that: the app is not
        // answering, and another request would wait out the timeout again.
        for (NSNumber *rung in @[@56, @40, @24]) {
          if (NSProcessInfo.processInfo.systemUptime >= deadline) return nil;
          NSString *error = nil;
          id snapshot = [self requestSnapshotForElement:root maxDepth:rung.integerValue
                                               maxNodes:IPURHostedProofMaxNodes error:&error];
          if (snapshot != nil) { *depth = rung.integerValue; return snapshot; }
          if ([error containsString:@"kAXErrorIPCTimeout"]) return nil;
        }
        return nil;
      }, diagnostic);
      // Recount each probe once. Unknown/ambiguous hits never become a vote.
      NSMutableDictionary *hostedVotes = [NSMutableDictionary dictionary];
      for (id hit in hits) {
        if (hit == NSNull.null) continue;
        NSNumber *owner = @([self pidForAXElement:hit]);
        if (candidates[owner] == nil) owner = owners[hit];
        if (owner != nil) hostedVotes[owner] = @([hostedVotes[owner] unsignedIntegerValue] + 1);
      }
      for (NSNumber *candidatePID in candidates) {
        if ([hostedVotes[candidatePID] unsignedIntegerValue] >= 5) {
          chosen = candidates[candidatePID]; chosenPID = candidatePID.intValue; break;
        }
      }
      if (chosen != nil) {
        // Keep only what this proof verified: older entries would otherwise
        // ride on the new timestamp.
        IPURHostedOwnerByPID = [NSMutableDictionary dictionary];
        IPURHostedOwnerCandidatePIDs = candidatePIDs;
        IPURHostedOwnerProvenAt = NSProcessInfo.processInfo.systemUptime;
        for (id hit in hits) {
          if (hit == NSNull.null || ![owners[hit] isEqual:@(chosenPID)]) continue;
          IPURHostedOwnerByPID[@([self pidForAXElement:hit])] = @(chosenPID);
        }
      }
    }
  }
  if (chosen == nil) {
    NSMutableArray *tally = [NSMutableArray array];
    NSUInteger missed = 0, hosted = 0;
    for (id hit in hits) {
      if (hit == NSNull.null) { missed++; continue; }
      if (candidates[@([self pidForAXElement:hit])] == nil) hosted++;
    }
    for (NSNumber *candidatePID in candidates) [tally addObject:[NSString stringWithFormat:@"%@=%lu", candidatePID, (unsigned long)[votes[candidatePID] unsignedIntegerValue]]];
    // Name the processes the hosted hits landed on (bundle id only, never
    // screen content): an iOS Face ID / passcode sheet over the app is hosted
    // by a system process that is not an active application, and the caller
    // should hand that to the person instead of retrying the read.
    NSMutableOrderedSet *hostedOwners = [NSMutableOrderedSet orderedSet];
    for (id hit in hits) {
      if (hit == NSNull.null) continue;
      int hitPID = [self pidForAXElement:hit];
      if (candidates[@(hitPID)] != nil) continue;
      // Fresh lookup: a recycled pid must not keep an old name here, since the
      // daemon decides from this name whether a person has to act. Bounded by
      // the nine probes, so no cap that could drop the auth process.
      [hostedOwners addObject:[NSString stringWithFormat:@"%d=%@", hitPID, [self bundleIDForPID:hitPID fresh:YES] ?: @"?"]];
    }
    NSString *ownersText = hostedOwners.count
      ? [@" hosted_owners:" stringByAppendingString:[hostedOwners.array componentsJoinedByString:@","]] : @"";
    // Report the spatial pattern without taking another snapshot. Rows are
    // top to bottom, columns left to right. Keep hosted_owners last.
    NSMutableString *grid = [NSMutableString string];
    if (hits.count == 9) {
      const NSUInteger order[] = {1, 5, 3, 8, 0, 6, 4, 7, 2};
      [grid appendFormat:@" grid:%.0fx%.0f:", center.x * 2, center.y * 2];
      for (NSUInteger i = 0; i < 9; i++) {
        if (i == 3 || i == 6) [grid appendString:@"/"];
        id hit = hits[order[i]];
        [grid appendString:hit == NSNull.null ? @"." :
          (candidates[@([self pidForAXElement:hit])] ? @"A" : @"H")];
      }
    }
    IPURForegroundDiagnosticText = [NSString stringWithFormat:@"votes %@ of %lu probes, %lu missed, %lu hosted;%@%@%@",
      [tally componentsJoinedByString:@" "], (unsigned long)hits.count, (unsigned long)missed, (unsigned long)hosted,
      diagnostic.length ? diagnostic : @" no hosted proof attempted", grid, ownersText];
  }
  if (chosen != nil) {
    if (pid != NULL) *pid = chosenPID;
    if (IPURUseRequestCache()) { IPURCachedForeground = chosen; IPURCachedForegroundPID = chosenPID; }
  }
  return chosen;
}

+ (nullable XCUIApplication *)applicationForPID:(int)pid
{
  if (pid <= 0) return nil;
  id monitor = IPURObject(XCUIDevice.sharedDevice, @"applicationMonitor");
  SEL selector = NSSelectorFromString(@"monitoredApplicationWithProcessIdentifier:");
  if (monitor == nil || ![monitor respondsToSelector:selector]) return nil;
  id application = nil;
  @try {
    application = ((IPURMsgSendObjectInt)objc_msgSend)(monitor, selector, pid);
  } @catch (__unused NSException *exception) {
    application = nil;
  }
  return [application isKindOfClass:XCUIApplication.class] ? application : nil;
}

+ (NSInteger)interfaceOrientation
{
  static XCUIApplication *springBoard;
  static NSInteger cached;
  static CFAbsoluteTime cachedAt;
  static dispatch_once_t once;
  static NSObject *lock;
  dispatch_once(&once, ^{
    springBoard = [[XCUIApplication alloc] initWithBundleIdentifier:IPURSpringBoardBundleID];
    lock = [NSObject new];
  });
  @synchronized(lock) {
    if (cachedAt > 0 && CFAbsoluteTimeGetCurrent() - cachedAt < 0.25) return cached;
  }
  SEL selector = NSSelectorFromString(@"interfaceOrientation");
  if (![springBoard respondsToSelector:selector]) return 0;
  NSInteger orientation = 0;
  @try {
    orientation = (NSInteger)((IPURMsgSendLongLong)objc_msgSend)(springBoard, selector);
  } @catch (__unused NSException *exception) {
    orientation = 0;
  }
  if (orientation < 1 || orientation > 4) orientation = 0;
  @synchronized(lock) {
    cached = orientation;
    cachedAt = CFAbsoluteTimeGetCurrent();
  }
  return orientation;
}

+ (nullable NSString *)bundleIDForPID:(int)pid
{
  return [self bundleIDForPID:pid fresh:NO];
}

+ (nullable NSString *)bundleIDForPID:(int)pid fresh:(BOOL)fresh
{
  if (pid <= 0) return nil;
  // pid -> bundle id, kept for 60 s: pids are recycled after an app quits, and a stale
  // entry would name the wrong app (one lookup per minute per pid is cheap).
  static const CFTimeInterval kBundleIDCacheTTL = 60;
  static NSMutableDictionary<NSNumber *, NSString *> *cache;
  static NSMutableDictionary<NSNumber *, NSNumber *> *cachedAt;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    cache = [NSMutableDictionary dictionary];
    cachedAt = [NSMutableDictionary dictionary];
  });
  CFAbsoluteTime now = CFAbsoluteTimeGetCurrent();
  @synchronized(cache) {
    NSString *cached = cache[@(pid)];
    NSNumber *storedAt = cachedAt[@(pid)];
    if (!fresh && cached != nil && storedAt != nil && now - storedAt.doubleValue < kBundleIDCacheTTL) return cached;
    [cache removeObjectForKey:@(pid)];
    [cachedAt removeObjectForKey:@(pid)];
  }
  id bundleID = IPURObject([self applicationForPID:pid], @"bundleID");
  if (![bundleID isKindOfClass:NSString.class] || [(NSString *)bundleID length] == 0) {
    // XCUIApplicationMonitor applicationProcessWithPID: knows processes XCTest did not launch.
    id monitor = IPURObject(XCUIDevice.sharedDevice, @"applicationMonitor");
    SEL processSelector = NSSelectorFromString(@"applicationProcessWithPID:");
    if (monitor != nil && [monitor respondsToSelector:processSelector]) {
      @try {
        id process = ((IPURMsgSendObjectInt)objc_msgSend)(monitor, processSelector, pid);
        bundleID = IPURObject(process, @"bundleID");
      } @catch (__unused NSException *exception) {
        bundleID = nil;
      }
    }
  }
  if ((![bundleID isKindOfClass:NSString.class] || [(NSString *)bundleID length] == 0)
      && pid == [self pidForAXElement:[self systemApplicationElement] ?: NSNull.null]) {
    bundleID = IPURSpringBoardBundleID;
  }
  if (![bundleID isKindOfClass:NSString.class] || [(NSString *)bundleID length] == 0) return nil;
  @synchronized(cache) {
    cache[@(pid)] = bundleID;
    cachedAt[@(pid)] = @(now);
  }
  return bundleID;
}

// MARK: - Accessibility tree

+ (NSString *)elementTypeName:(NSInteger)elementType
{
  static NSArray<NSString *> *names;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    // XCUIElementType raw values 0…82, in declaration order (XCUIElementTypes.h).
    names = @[
      @"Any", @"Other", @"Application", @"Group", @"Window", @"Sheet", @"Drawer", @"Alert",
      @"Dialog", @"Button", @"RadioButton", @"RadioGroup", @"CheckBox", @"DisclosureTriangle",
      @"PopUpButton", @"ComboBox", @"MenuButton", @"ToolbarButton", @"Popover", @"Keyboard",
      @"Key", @"NavigationBar", @"TabBar", @"TabGroup", @"Toolbar", @"StatusBar", @"Table",
      @"TableRow", @"TableColumn", @"Outline", @"OutlineRow", @"Browser", @"CollectionView",
      @"Slider", @"PageIndicator", @"ProgressIndicator", @"ActivityIndicator",
      @"SegmentedControl", @"Picker", @"PickerWheel", @"Switch", @"Toggle", @"Link", @"Image",
      @"Icon", @"SearchField", @"ScrollView", @"ScrollBar", @"StaticText", @"TextField",
      @"SecureTextField", @"DatePicker", @"TextView", @"Menu", @"MenuItem", @"MenuBar",
      @"MenuBarItem", @"Map", @"WebView", @"IncrementArrow", @"DecrementArrow", @"Timeline",
      @"RatingIndicator", @"ValueIndicator", @"SplitGroup", @"Splitter", @"RelevanceIndicator",
      @"ColorWell", @"HelpTag", @"Matte", @"DockItem", @"Ruler", @"RulerMarker", @"Grid",
      @"LevelIndicator", @"Cell", @"LayoutArea", @"LayoutItem", @"Handle", @"Stepper", @"Tab",
      @"TouchBar", @"StatusItem",
    ];
  });
  NSString *name = (elementType >= 0 && elementType < (NSInteger)names.count) ? names[elementType] : @"Other";
  return [@"XCUIElementType" stringByAppendingString:name];
}

/// The nine AX attributes the serializer reads, mapped from snapshot key paths by XCElementSnapshot
/// (the AX server ignores raw key-path strings). The mapper adds expensive extras (automation type,
/// window display id, base type); only the nine needed attributes are kept.
+ (NSArray *)snapshotAttributes
{
  static NSArray *attributes;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    NSArray<NSString *> *keyPaths = @[
      @"elementType", @"identifier", @"label", @"value", @"placeholderValue", @"frame",
      @"enabled", @"selected", @"hasFocus", @"children",
    ];
    NSArray *mappedAttributes = keyPaths;
    Class snapshotClass = NSClassFromString(@"XCElementSnapshot");
    SEL mapSelector = NSSelectorFromString(@"axAttributesForElementSnapshotKeyPaths:isMacOS:");
    if ([snapshotClass respondsToSelector:mapSelector]) {
      id mapped = ((IPURMsgSendMapAttributes)objc_msgSend)(snapshotClass, mapSelector, keyPaths, NO);
      if ([mapped isKindOfClass:NSSet.class]) mapped = [(NSSet *)mapped allObjects];
      if ([mapped isKindOfClass:NSArray.class] && [(NSArray *)mapped count] > 0) {
        NSArray<NSString *> *needed = @[
          @"ElementType", @"Identifier", @"Label", @"Value", @"PlaceholderValue", @"Frame",
          @"Enabled", @"Selected", @"Focus",
        ];
        NSMutableArray *filtered = [NSMutableArray array];
        for (id attribute in (NSArray *)mapped) {
          NSString *name = [attribute description];
          for (NSString *suffix in needed) {
            if ([name hasSuffix:suffix]) {
              [filtered addObject:attribute];
              break;
            }
          }
        }
        mappedAttributes = filtered.count > 0 ? filtered.copy : mapped;
      }
    }
    attributes = mappedAttributes;
  });
  return attributes;
}

+ (nullable NSNumber *)editableStateForAXElement:(id)element
{
  // Do not add optional state to every tree snapshot. Older AX providers may
  // not map or expose this attribute; that is unknown, not an editable field.
  id client = [self axClient];
  Class snapshotClass = NSClassFromString(@"XCElementSnapshot");
  SEL mapper = NSSelectorFromString(@"axAttributesForElementSnapshotKeyPaths:isMacOS:");
  SEL reader = NSSelectorFromString(@"attributesForElement:attributes:error:");
  if (![snapshotClass respondsToSelector:mapper] || ![client respondsToSelector:reader]) return nil;
  @try {
    id mapped = ((IPURMsgSendMapAttributes)objc_msgSend)(snapshotClass, mapper, @[@"isEditable"], NO);
    if ([mapped isKindOfClass:NSSet.class]) mapped = [mapped allObjects];
    if (![mapped isKindOfClass:NSArray.class]) return nil;
    NSMutableArray *attributes = [NSMutableArray array];
    for (id attribute in mapped) {
      if ([[attribute description] hasSuffix:@"Editable"]) [attributes addObject:attribute];
    }
    if (attributes.count != 1) return nil;
    NSMethodSignature *signature = [client methodSignatureForSelector:reader];
    if (signature.numberOfArguments != 5 || signature.methodReturnType[0] != '@'
        || [signature getArgumentTypeAtIndex:2][0] != '@'
        || [signature getArgumentTypeAtIndex:3][0] != '@'
        || strcmp([signature getArgumentTypeAtIndex:4], "^@") != 0) return nil;
    typedef id (*ReadAttributes)(id, SEL, id, id, NSError **);
    NSError *error = nil;
    id values = ((ReadAttributes)objc_msgSend)(client, reader, element, attributes, &error);
    if (error || ![values isKindOfClass:NSDictionary.class]) return nil;
    id value = values[attributes.firstObject];
    if ([value isKindOfClass:NSNumber.class]
        && strchr("cCsSiIlLqQB", [value objCType][0]) != NULL
        && ([value doubleValue] == 0 || [value doubleValue] == 1)) return @([value boolValue]);
    if ([value isKindOfClass:NSString.class]) {
      NSString *text = [[value stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet] lowercaseString];
      if ([text isEqual:@"0"] || [text isEqual:@"false"]) return @NO;
      if ([text isEqual:@"1"] || [text isEqual:@"true"]) return @YES;
    }
  } @catch (__unused NSException *exception) { return nil; }
  return nil;
}

+ (nullable NSDictionary<NSString *, id> *)readValueForAXElement:(id)element
                                               maxUTF16Length:(NSUInteger)limit
                                                  placeholder:(NSString *)placeholder
                                                        error:(NSString **)errorMessage
{
  id client = [self axClient];
  SEL selector = NSSelectorFromString(@"attributesForElement:attributes:error:");
  if (client == nil || ![client respondsToSelector:selector]) {
    if (errorMessage) *errorMessage = @"full AX value read unavailable";
    return nil;
  }
  NSMethodSignature *signature = [client methodSignatureForSelector:selector];
  if (signature.numberOfArguments != 5 || signature.methodReturnType[0] != '@' ||
      [signature getArgumentTypeAtIndex:2][0] != '@' ||
      [signature getArgumentTypeAtIndex:3][0] != '@' ||
      [signature getArgumentTypeAtIndex:4][0] != '^' || [signature getArgumentTypeAtIndex:4][1] != '@') {
    if (errorMessage) {
      *errorMessage = signature.numberOfArguments == 5
        ? [NSString stringWithFormat:@"full AX value selector shape unavailable (return=%s, arg2=%s, arg3=%s, arg4=%s)",
           signature.methodReturnType, [signature getArgumentTypeAtIndex:2],
           [signature getArgumentTypeAtIndex:3], [signature getArgumentTypeAtIndex:4]]
        : @"full AX value selector argument count unavailable";
    }
    return nil;
  }
  NSError *error = nil;
  id attributes = nil;
  @try {
    typedef id (*ReadAttributes)(id, SEL, id, id, NSError **);
    attributes = ((ReadAttributes)objc_msgSend)(client, selector, element,
      @[@"XC_kAXXCAttributeValue"], &error);
  } @catch (__unused NSException *exception) {
    if (errorMessage) *errorMessage = @"full AX value read raised an exception";
    return nil;
  }
  if (error != nil) {
    if (errorMessage) *errorMessage = @"full AX value read failed";
    return nil;
  }
  if (![attributes isKindOfClass:NSDictionary.class] || attributes[@"XC_kAXXCAttributeValue"] == nil) {
    if (errorMessage) *errorMessage = @"full AX value attribute unavailable";
    return nil;
  }
  id raw = attributes[@"XC_kAXXCAttributeValue"];
  if (raw != NSNull.null && ![raw isKindOfClass:NSString.class] && ![raw isKindOfClass:NSNumber.class]) {
    if (errorMessage) *errorMessage = @"full AX value is not scalar";
    return nil;
  }
  NSString *value = raw == NSNull.null ? nil : ([raw isKindOfClass:NSString.class] ? raw : [(NSNumber *)raw stringValue]);
  NSUInteger total = value.length;
  limit = MAX((NSUInteger)1, MIN((NSUInteger)65536, limit));
  NSUInteger end = MIN(total, limit);
  if (end < total && end > 0 && CFStringIsSurrogateHighCharacter([value characterAtIndex:end - 1]) &&
      CFStringIsSurrogateLowCharacter([value characterAtIndex:end])) end -= 1;
  NSMutableDictionary *result = [@{@"value": value == nil ? (id)NSNull.null : [value substringToIndex:end],
           @"complete": end == total ? @YES : @NO, @"truncated": end < total ? @YES : @NO,
           @"utf16_length": @(total), @"returned_utf16_length": @(end),
           @"limit_utf16": @(limit), @"source": @"ax_value_attribute"} mutableCopy];
  // Compare before clipping, including when the caller requests only one UTF-16
  // unit. This private flag alone does not establish that the field is empty.
  result[@"_value_matches_placeholder"] = @([value isEqualToString:placeholder] && placeholder.length > 0);
  return result;
}


// Selection metadata belongs to the same live AX element as its value. Keep the
// actual text private to input operations; the read-only route exposes only counts.
static NSDictionary *IPURReadTextSelection(id client, id element, NSString **errorMessage)
{
  SEL read = NSSelectorFromString(@"attributesForElement:attributes:error:");
  if (client == nil || ![client respondsToSelector:read]) {
    if (errorMessage) *errorMessage = @"AX text selection read unavailable";
    return nil;
  }
  NSMethodSignature *signature = [client methodSignatureForSelector:read];
  if (signature.numberOfArguments != 5 || signature.methodReturnType[0] != '@' ||
      [signature getArgumentTypeAtIndex:4][0] != '^') {
    if (errorMessage) *errorMessage = @"AX text selection read signature unavailable";
    return nil;
  }
  @try {
    NSError *error = nil;
    id attributes = ((id (*)(id, SEL, id, id, NSError **))objc_msgSend)(client, read, element,
      @[@"XC_kAXXCAttributeValue", @"XC_kAXXCAttributeSelectedTextRange"], &error);
    if (![attributes isKindOfClass:NSDictionary.class]) {
      if (errorMessage) *errorMessage = @"AX text selection response unavailable";
      return nil;
    }
    if (error != nil) {
      if (errorMessage) *errorMessage = @"AX text selection read failed";
      return nil;
    }
    id value = attributes[@"XC_kAXXCAttributeValue"];
    id selected = attributes[@"XC_kAXXCAttributeSelectedTextRange"];
    NSString *text = value == NSNull.null ? @"" : ([value isKindOfClass:NSString.class] ? value : nil);
    if (text == nil && [value isKindOfClass:NSNumber.class]) text = [value stringValue];
    BOOL nsRange = [selected isKindOfClass:NSValue.class] && strcmp([selected objCType], @encode(NSRange)) == 0;
    BOOL cfRange = [selected isKindOfClass:NSValue.class] && strcmp([selected objCType], @encode(CFRange)) == 0;
    BOOL stringRange = [selected isKindOfClass:NSString.class];
    if (text == nil || (!nsRange && !cfRange && !stringRange)) {
      if (errorMessage) *errorMessage = [NSString stringWithFormat:@"AX selected range unavailable (%@)", NSStringFromClass([selected class]) ?: @"none"];
      return nil;
    }
    NSRange range;
    if (nsRange) range = [selected rangeValue];
    else if (stringRange) {
      NSScanner *scanner = [NSScanner scannerWithString:selected];
      unsigned long long location, length;
      if (![scanner scanString:@"{" intoString:NULL] || ![scanner scanUnsignedLongLong:&location] ||
          ![scanner scanString:@"," intoString:NULL] || ![scanner scanUnsignedLongLong:&length] ||
          ![scanner scanString:@"}" intoString:NULL] || !scanner.isAtEnd ||
          location > NSUIntegerMax || length > NSUIntegerMax) {
        if (errorMessage) *errorMessage = @"AX selected range string is malformed";
        return nil;
      }
      range = NSMakeRange((NSUInteger)location, (NSUInteger)length);
    } else {
      CFRange raw;
      [selected getValue:&raw size:sizeof(raw)];
      if (raw.location < 0 || raw.length < 0) return nil;
      range = NSMakeRange((NSUInteger)raw.location, (NSUInteger)raw.length);
    }
    if (range.location > text.length || range.length > text.length - range.location) {
      if (errorMessage) *errorMessage = @"AX selected range is inconsistent with the current value";
      return nil;
    }
    return @{@"text": text, @"range": selected, @"location": @(range.location), @"length": @(range.length), @"utf16_length": @(text.length)};
  } @catch (__unused NSException *exception) {
    if (errorMessage) *errorMessage = @"AX text selection read raised an exception";
    return nil;
  }
}

+ (nullable NSString *)shortClearKeysForAXElement:(id)element error:(NSString **)errorMessage
{
  NSDictionary *state = IPURReadTextSelection([self axClient], element, errorMessage);
  if (state == nil) return nil;
  NSString *text = state[@"text"];
  if (text.length > 100) return nil;
  NSUInteger start = [state[@"location"] unsignedIntegerValue];
  NSUInteger end = start + [state[@"length"] unsignedIntegerValue];
  // Avoid splitting a composed character when translating a UTF-16 selection
  // into keyboard deletions. Such a caret uses confirmed Select All instead.
  for (NSNumber *boundary in @[@(start), @(end)]) {
    NSUInteger index = boundary.unsignedIntegerValue;
    if (index < text.length && [text rangeOfComposedCharacterSequenceAtIndex:index].location != index) return nil;
  }
  // This text-event path implements backspace reliably, but does not deliver
  // forward-delete on all iOS runtimes. Only plan deletion when no suffix remains.
  // Other caret positions use confirmed Select All before any destructive input.
  if (end != text.length) return nil;
  __block NSUInteger before = 0;
  [text enumerateSubstringsInRange:NSMakeRange(0, start) options:NSStringEnumerationByComposedCharacterSequences
    usingBlock:^(__unused NSString *substring, __unused NSRange range, __unused NSRange enclosing, __unused BOOL *stop) { before++; }];
  NSMutableString *keys = [NSMutableString string];
  if (end > start) [keys appendString:@"\b"];
  for (NSUInteger i = 0; i < before; i++) [keys appendString:@"\b"];
  // Do not append deletes beyond the initial value/selection's composed
  // characters. An App may focus another field when this one becomes empty.
  return keys;
}

static NSString *IPURSynthesize(id record, id path);
static unsigned long long IPURMainDisplayID(void);

static BOOL IPURTextSelectionSynthesisAvailable(void)
{
  Class record = NSClassFromString(@"XCSynthesizedEventRecord");
  Class path = NSClassFromString(@"XCPointerEventPath");
  SEL key = NSSelectorFromString(@"typeKey:modifiers:atOffset:");
  NSMethodSignature *signature = [path instanceMethodSignatureForSelector:key];
  return [record instancesRespondToSelector:NSSelectorFromString(@"initWithName:displayID:")] &&
    [record instancesRespondToSelector:NSSelectorFromString(@"setTargetProcessID:")] &&
    [record instancesRespondToSelector:NSSelectorFromString(@"synthesizeWithError:")] &&
    [path instancesRespondToSelector:NSSelectorFromString(@"initForTextInput")] &&
    signature.numberOfArguments == 5 && signature.methodReturnType[0] == 'v' &&
    [signature getArgumentTypeAtIndex:2][0] == '@' &&
    strchr("QL", [signature getArgumentTypeAtIndex:3][0]) != NULL &&
    [signature getArgumentTypeAtIndex:4][0] == 'd';
}

+ (nullable NSDictionary<NSString *, NSNumber *> *)textSelectionForAXElement:(id)element error:(NSString **)errorMessage
{
  id client = [self axClient];
  NSDictionary *state = IPURReadTextSelection(client, element, errorMessage);
  if (state == nil) return nil;
  return @{@"location": state[@"location"], @"length": state[@"length"], @"utf16_length": state[@"utf16_length"],
           @"can_select": IPURTextSelectionSynthesisAvailable() ? @YES : @NO};
}

+ (nullable NSDictionary<NSString *, id> *)selectAllTextForAXElement:(id)element pid:(int)pid retryState:(NSDictionary<NSString *, id> *)retryState error:(NSString **)errorMessage
{
  id client = [self axClient];
  NSDictionary *before = IPURReadTextSelection(client, element, errorMessage);
  if (before == nil) return nil;
  NSString *text = [before[@"text"] copy];
  if (retryState != nil && (![retryState[@"retry_value"] isKindOfClass:NSString.class] ||
                            ![retryState[@"retry_value"] isEqualToString:text])) {
    if (errorMessage) *errorMessage = @"value changed before selection retry; no further key was sent";
    return nil;
  }
  if (pid <= 0 || [self pidForAXElement:element] != pid) {
    if (errorMessage) *errorMessage = @"selection process no longer matches; nothing was sent";
    return nil;
  }
  if (text.length > 0 && ([before[@"location"] unsignedIntegerValue] != 0 || [before[@"length"] unsignedIntegerValue] != text.length)) {
    if (retryState != nil && (![before[@"location"] isEqual:retryState[@"location"]] ||
                              ![before[@"length"] isEqual:retryState[@"length"]])) {
      if (errorMessage) *errorMessage = @"selection changed before retry; no further key was sent";
      return nil;
    }
    @try {
      Class pathClass = NSClassFromString(@"XCPointerEventPath");
      SEL key = NSSelectorFromString(@"typeKey:modifiers:atOffset:");
      if (!IPURTextSelectionSynthesisAvailable()) {
        if (errorMessage) *errorMessage = @"targeted selection key unavailable; nothing was sent";
        return nil;
      }
      Class recordClass = NSClassFromString(@"XCSynthesizedEventRecord");
      SEL initRecord = NSSelectorFromString(@"initWithName:displayID:");
      SEL target = NSSelectorFromString(@"setTargetProcessID:");
      if (![recordClass instancesRespondToSelector:initRecord] || ![recordClass instancesRespondToSelector:target]) {
        if (errorMessage) *errorMessage = @"targeted selection record unavailable; nothing was sent";
        return nil;
      }
      // Keyboard records use the main display and no touch orientation, matching
      // XCTest's keyboard-event shape. They retain the original target process.
      id record = ((id (*)(id, SEL, id, unsigned long long))objc_msgSend)(
        [recordClass alloc], initRecord, @"ipu-select-all", IPURMainDisplayID());
      if (record == nil) { if (errorMessage) *errorMessage = @"selection record unavailable; nothing was sent"; return nil; }
      ((IPURMsgSendSetLongLong)objc_msgSend)(record, target, (long long)pid);
      id path = ((id (*)(id, SEL))objc_msgSend)([pathClass alloc], NSSelectorFromString(@"initForTextInput"));
      if (path == nil) { if (errorMessage) *errorMessage = @"selection key path unavailable; nothing was sent"; return nil; }
      ((void (*)(id, SEL, id, unsigned long long, double))objc_msgSend)(path, key, @"a", (unsigned long long)XCUIKeyModifierCommand, 0.0);
      NSString *failure = IPURSynthesize(record, path);
      if (failure != nil) { if (errorMessage) *errorMessage = @"selection key outcome unknown; no delete was sent"; return nil; }
    } @catch (__unused NSException *exception) {
      if (errorMessage) *errorMessage = @"selection key raised an exception; no delete was sent";
      return nil;
    }
  }
  NSTimeInterval until = NSProcessInfo.processInfo.systemUptime + 0.75;
  BOOL selectionUnchanged = YES;
  for (;;) {
    NSDictionary *after = IPURReadTextSelection(client, element, errorMessage);
    if (after == nil) return nil;
    if (after != nil && ![after[@"text"] isEqualToString:text]) {
      if (errorMessage) *errorMessage = @"value changed during selection; no delete was sent";
      return nil;
    }
    if (after != nil && [after[@"location"] unsignedIntegerValue] == 0 &&
        [after[@"length"] unsignedIntegerValue] == text.length) break;
    if (![after[@"location"] isEqual:before[@"location"]] || ![after[@"length"] isEqual:before[@"length"]]) selectionUnchanged = NO;
    if (NSProcessInfo.processInfo.systemUptime >= until) {
      if (selectionUnchanged && [after[@"location"] isEqual:before[@"location"]] && [after[@"length"] isEqual:before[@"length"]]) {
        // Synthesis acknowledged, all readbacks succeeded and the original value
        // and selection are unchanged. No destructive input has been dispatched.
        return @{@"confirmed": @NO, @"no_effect": @YES, @"retry_value": text,
                 @"location": before[@"location"], @"length": before[@"length"],
                 @"utf16_length": @(text.length)};
      }
      if (errorMessage) *errorMessage = @"full selection could not be confirmed; no delete was sent";
      return nil;
    }
    [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.02]];
  }
  return @{@"confirmed": @YES, @"utf16_length": @(text.length), @"location": @0, @"length": @(text.length)};
}

+ (nullable id)requestSnapshotForElement:(id)element
                                maxDepth:(NSInteger)maxDepth
                                maxNodes:(NSInteger)maxNodes
                                   error:(NSString **)errorMessage
{
  id axClient = [self axClient];
  SEL selector = NSSelectorFromString(@"requestSnapshotForElement:attributes:parameters:error:");
  if (axClient == nil || ![axClient respondsToSelector:selector]) {
    if (errorMessage) *errorMessage = @"XCAXClient requestSnapshotForElement:attributes:parameters:error: unavailable";
    return nil;
  }
  NSMutableDictionary *parameters = [NSMutableDictionary dictionary];
  id defaults = IPURObject(axClient, @"defaultParameters");
  if ([defaults isKindOfClass:NSDictionary.class]) [parameters addEntriesFromDictionary:defaults];
  parameters[@"maxDepth"] = @(MAX(1, maxDepth));
  parameters[@"maxChildren"] = @(MAX(1, maxNodes));
  parameters[@"maxArrayCount"] = @(MAX(1, maxNodes));
  parameters[@"traverseFromParentsToChildren"] = @YES;

  NSError *error = nil;
  id result = nil;
  @try {
    result = ((IPURMsgSendSnapshotRequest)objc_msgSend)(
      axClient, selector, element, [self snapshotAttributes], parameters.copy, &error);
  } @catch (NSException *exception) {
    if (errorMessage) *errorMessage = [NSString stringWithFormat:@"%@: %@", exception.name, exception.reason];
    return nil;
  }
  if (result == nil) {
    if (errorMessage) *errorMessage = error.localizedDescription ?: @"AX snapshot request returned nil";
    return nil;
  }
  id root = nil;
  @try {
    root = [result valueForKey:@"_rootElementSnapshot"];
  } @catch (__unused NSException *exception) {
    root = nil;
  }
  return root ?: result;
}

static id IPURKVC(id snapshot, NSString *key)
{
  @try {
    id value = [snapshot valueForKey:key];
    return value == NSNull.null ? nil : value;
  } @catch (__unused NSException *exception) {
    return nil;
  }
}

static NSString *IPURNonEmptyString(id value)
{
  if (value == nil) return nil;
  NSString *string = [value isKindOfClass:NSString.class] ? value : [value description];
  return string.length > 0 ? string : nil;
}

static NSString *IPURValueString(id value)
{
  if (value == nil) return nil;
  if ([value isKindOfClass:NSString.class]) return value;
  if ([value isKindOfClass:NSNumber.class]) return [(NSNumber *)value stringValue];
  return [value description];
}

static NSDictionary *IPURRect(id snapshot)
{
  CGRect frame = CGRectZero;
  id value = IPURKVC(snapshot, @"frame");
  if ([value isKindOfClass:NSValue.class] && strcmp([(NSValue *)value objCType], @encode(CGRect)) == 0) {
    [(NSValue *)value getValue:&frame];
  }
  if (CGRectIsNull(frame) || CGRectIsInfinite(frame)) frame = CGRectZero;
  return @{
    @"x": @(frame.origin.x),
    @"y": @(frame.origin.y),
    @"width": @(frame.size.width),
    @"height": @(frame.size.height),
  };
}

// The screen is read from the system root and the active applications' roots (shallow snapshots)
// and kept for a short while: every touch needs it, and a snapshot round trip before each one is
// too slow. It is not kept for the runner's lifetime: a foldable (iPhone Duo, issue #447) changes
// screens when it is opened or closed, and a size read on the other display refused every point
// beyond it. The UIKit fallback is kept for one command request only, so a later call tries the
// snapshots again.
static CGSize IPURRecentScreenSize;
static CFAbsoluteTime IPURRecentScreenSizeAt = 0;
static const CFTimeInterval IPURScreenSizeTTL = 1.0;

static CGSize IPURSnapshotFrameSize(id snapshot)
{
  CGRect frame = CGRectZero;
  id value = IPURKVC(snapshot, @"frame");
  if ([value isKindOfClass:NSValue.class] && strcmp([(NSValue *)value objCType], @encode(CGRect)) == 0) {
    [(NSValue *)value getValue:&frame];
  }
  return IPURScreenSizeFromFrame(frame, CGSizeZero);
}

+ (CGSize)screenSizePoints
{
  @synchronized (self) {
    if (IPURRecentScreenSizeAt > 0
        && CFAbsoluteTimeGetCurrent() - IPURRecentScreenSizeAt < IPURScreenSizeTTL) {
      return IPURRecentScreenSize;
    }
  }
  if (IPURUseRequestCache() && IPURCachedScreenSize != nil) return IPURCachedScreenSize.CGSizeValue;
  // Read roots only: no foreground resolution (which itself needs screenCenter), children, or
  // application content. UIKit's nativeBounds can be compatibility-sized too.
  NSMutableArray *elements = [NSMutableArray array];
  id system = [self systemApplicationElement];
  if (system != nil) [elements addObject:system];
  for (id element in [self activeApplicationElements]) {
    if (element != system) [elements addObject:element];
  }
  CGRect frames[8];
  size_t count = 0;
  for (id element in elements) {
    if (count == sizeof(frames) / sizeof(frames[0])) break;
    id snapshot = [self requestSnapshotForElement:element maxDepth:1 maxNodes:1 error:NULL];
    CGSize size = IPURSnapshotFrameSize(snapshot);
    if (size.width > 0) frames[count++] = CGRectMake(0, 0, size.width, size.height);
  }
  CGSize screenSize = IPURScreenSizeFromFrames(frames, count, CGSizeZero);
  if (screenSize.width > 0) {
    @synchronized (self) {
      IPURRecentScreenSize = screenSize;
      IPURRecentScreenSizeAt = CFAbsoluteTimeGetCurrent();
    }
    return screenSize;
  }
  CGSize size = UIScreen.mainScreen.bounds.size;
  if (IPURUseRequestCache()) IPURCachedScreenSize = [NSValue valueWithCGSize:size];
  return size;
}

static NSString *IPURBoolString(id snapshot, NSString *key)
{
  id value = IPURKVC(snapshot, key);
  if ([value isKindOfClass:NSNumber.class]) {
    const char *type = [value objCType];
    if (strlen(type) != 1 || strchr("cCsSiIlLqQB", type[0]) == NULL) return nil;
    double number = [value doubleValue];
    if (number == 0) return @"0";
    if (number == 1) return @"1";
  } else if ([value isKindOfClass:NSString.class]) {
    NSString *text = [[value stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet] lowercaseString];
    if ([text isEqual:@"0"] || [text isEqual:@"false"]) return @"0";
    if ([text isEqual:@"1"] || [text isEqual:@"true"]) return @"1";
  }
  return nil;
}

static NSArray *IPURChildren(id snapshot)
{
  id children = IPURKVC(snapshot, @"children");
  return [children isKindOfClass:NSArray.class] ? children : @[];
}

/// One snapshot node in runner's /source?format=json shape. No isVisible / isAccessible / isHittable:
/// computing them costs extra AX round trips per node, which is exactly what this runner avoids.
static NSMutableDictionary *IPURSerialize(
  id snapshot, NSInteger depth, IPURWalk *walk, NSMutableArray<IPURFrontier *> *leaves)
{
  if (snapshot == nil) return nil;
  if (walk->nodeCount >= walk->maxNodes) {
    walk->truncated = YES;
    return nil;
  }
  walk->nodeCount += 1;

  NSMutableDictionary *node = [NSMutableDictionary dictionaryWithCapacity:12];
  id typeValue = IPURKVC(snapshot, @"elementType");
  NSInteger elementType = [typeValue respondsToSelector:@selector(integerValue)] ? [typeValue integerValue] : 1;
  NSString *identifier = IPURNonEmptyString(IPURKVC(snapshot, @"identifier"));
  NSString *label = IPURNonEmptyString(IPURKVC(snapshot, @"label"));
  NSString *value = IPURValueString(IPURKVC(snapshot, @"value"));
  NSString *placeholder = IPURNonEmptyString(IPURKVC(snapshot, @"placeholderValue"));

  node[@"type"] = [IPURBridge elementTypeName:elementType];
  node[@"label"] = label ?: (id)NSNull.null;
  // runner's name: the identifier when there is one, else the label. It duplicates
  // rawIdentifier/label, but the daemon's tree parser reads `name` (crates/server/src/runner.rs,
  // core element_selector), so it stays as part of the wire format.
  node[@"name"] = identifier ?: label ?: (id)NSNull.null;
  node[@"value"] = value ?: (id)NSNull.null;
  id valueTruncated = IPURKVC(snapshot, @"isTruncatedValue");
  if (![node[@"type"] isEqual:@"XCUIElementTypeSecureTextField"] && [valueTruncated isKindOfClass:NSNumber.class]) node[@"value_truncated"] = @([valueTruncated boolValue]);
  node[@"rawIdentifier"] = identifier ?: (id)NSNull.null;
  node[@"placeholderValue"] = placeholder ?: (id)NSNull.null;
  node[@"rect"] = IPURRect(snapshot);
  NSString *enabled = IPURBoolString(snapshot, @"enabled");
  if (enabled != nil) node[@"isEnabled"] = enabled;
  // hasKeyboardFocus decides where typed text goes: a text field holding the keyboard reports
  // only it (hardware: Settings' search field, iOS 27). hasFocus is the focus engine's
  // (tvOS-style) flag, true on most links and texts of a web page (hardware: 210 of 221 rows on
  // a PayPay screen, iOS 27), so it counts only where hasKeyboardFocus is not reported.
  NSString *focus = IPURBoolString(snapshot, @"hasFocus");
  NSString *keyboardFocus = IPURBoolString(snapshot, @"hasKeyboardFocus");
  if ([keyboardFocus isEqual:@"1"]) node[@"isFocused"] = @"1";
  else if (keyboardFocus != nil) { if (focus != nil) node[@"isFocused"] = @"0"; }
  else if ([focus isEqual:@"1"]) node[@"isFocused"] = @"1";
  NSString *selected = IPURBoolString(snapshot, @"selected");
  if (selected != nil) node[@"isSelected"] = selected;
  if (walk->includeElements) {
    id element = IPURKVC(snapshot, @"accessibilityElement");
    if (element != nil) node[IPURNodeAXElementKey] = element;
  }

  NSMutableArray *children = [NSMutableArray array];
  for (id child in IPURChildren(snapshot)) {
    NSMutableDictionary *childNode = IPURSerialize(child, depth + 1, walk, leaves);
    if (childNode != nil) [children addObject:childNode];
    if (walk->nodeCount >= walk->maxNodes) {
      walk->truncated = YES;
      break;
    }
  }
  if (children.count > 0) {
    node[@"children"] = children;
  } else if (leaves != nil) {
    IPURFrontier *leaf = [[IPURFrontier alloc] init];
    leaf.snapshot = snapshot;
    leaf.node = node;
    leaf.depth = depth;
    [leaves addObject:leaf];
  }
  return node;
}

/// Only childless nodes on the request's deepest possible level can be branches whose children
/// the server withheld (it emits `maxDepth` node levels, so the deepest is maxDepth - 1).
static NSMutableArray<IPURFrontier *> *IPURCappedFrontiers(NSArray<IPURFrontier *> *leaves, NSInteger maxDepth)
{
  NSMutableArray<IPURFrontier *> *frontiers = [NSMutableArray array];
  NSInteger deepest = -1;
  for (IPURFrontier *leaf in leaves) deepest = MAX(deepest, leaf.depth);
  if (deepest < maxDepth - 1) return frontiers;
  for (IPURFrontier *leaf in leaves) {
    if (leaf.depth == deepest) [frontiers addObject:leaf];
  }
  return frontiers;
}

/// A remembered depth expires: the app may have left the screen that needed it (the key is a pid,
/// and the same app on a lighter screen accepts the full depth again).
static const NSTimeInterval IPURRememberedDepthSeconds = 30;

static NSMutableDictionary<NSString *, NSDate *> *IPURAcceptedDepthTimes(void)
{
  static NSMutableDictionary<NSString *, NSDate *> *times;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    times = [NSMutableDictionary dictionary];
  });
  return times;
}

static NSMutableDictionary<NSString *, NSNumber *> *IPURAcceptedDepths(void)
{
  static NSMutableDictionary<NSString *, NSNumber *> *depths;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    depths = [NSMutableDictionary dictionary];
  });
  return depths;
}

+ (NSDictionary<NSString *, id> *)runnerTreeForAXElement:(id)axElement
                                             maxDepth:(NSInteger)maxDepth
                                             maxNodes:(NSInteger)maxNodes
                                   extensionCallLimit:(NSInteger)extensionCallLimit
                                          rememberKey:(nullable NSString *)rememberKey
{
  return [self runnerTreeForAXElement:axElement
                          maxDepth:maxDepth
                          maxNodes:maxNodes
                extensionCallLimit:extensionCallLimit
                       rememberKey:rememberKey
                   includeElements:NO];
}

+ (NSDictionary<NSString *, id> *)runnerTreeForAXElement:(id)axElement
                                             maxDepth:(NSInteger)maxDepth
                                             maxNodes:(NSInteger)maxNodes
                                   extensionCallLimit:(NSInteger)extensionCallLimit
                                          rememberKey:(nullable NSString *)rememberKey
                                      includeElements:(BOOL)includeElements
{
  return [self runnerTreeForAXElement:axElement maxDepth:maxDepth maxNodes:maxNodes
                  extensionCallLimit:extensionCallLimit rememberKey:rememberKey
                      includeElements:includeElements budgetMs:0];
}

+ (NSDictionary<NSString *, id> *)runnerTreeForAXElement:(id)axElement
                                             maxDepth:(NSInteger)maxDepth
                                             maxNodes:(NSInteger)maxNodes
                                   extensionCallLimit:(NSInteger)extensionCallLimit
                                          rememberKey:(nullable NSString *)rememberKey
                                      includeElements:(BOOL)includeElements
                                             budgetMs:(NSInteger)budgetMs
{
  // Monotonic, shared by the depth ladder and all frontier expansion calls.
  NSTimeInterval deadline = budgetMs > 0 ? NSProcessInfo.processInfo.systemUptime + budgetMs / 1000.0 : 0;
  BOOL (^expired)(void) = ^BOOL { return deadline > 0 && NSProcessInfo.processInfo.systemUptime >= deadline; };
  maxDepth = MAX(1, maxDepth);
  maxNodes = MAX(1, maxNodes);
  NSMutableArray<NSNumber *> *depths = [NSMutableArray arrayWithObject:@(maxDepth)];
  for (size_t index = 0; index < sizeof(IPURDepthLadder) / sizeof(IPURDepthLadder[0]); index++) {
    if (IPURDepthLadder[index] < maxDepth) [depths addObject:@(IPURDepthLadder[index])];
  }
  NSNumber *remembered = nil;
  if (rememberKey != nil) {
    @synchronized(IPURAcceptedDepths()) {
      remembered = IPURAcceptedDepths()[rememberKey];
      NSDate *at = IPURAcceptedDepthTimes()[rememberKey];
      if (remembered != nil && (at == nil || -at.timeIntervalSinceNow > IPURRememberedDepthSeconds)) {
        [IPURAcceptedDepths() removeObjectForKey:rememberKey];
        [IPURAcceptedDepthTimes() removeObjectForKey:rememberKey];
        remembered = nil;
      }
    }
  }
  if (remembered != nil && remembered.integerValue < maxDepth) {
    NSIndexSet *keep = [depths indexesOfObjectsPassingTest:^BOOL(NSNumber *depth, NSUInteger idx, BOOL *stop) {
      return depth.integerValue <= remembered.integerValue;
    }];
    if (keep.count > 0) depths = [[depths objectsAtIndexes:keep] mutableCopy];
  }

  id root = nil;
  NSInteger acceptedDepth = 0;
  NSString *lastError = @"AX snapshot request failed";
  for (NSNumber *depth in depths) {
    if (expired()) break;
    NSString *error = nil;
    root = [self requestSnapshotForElement:axElement maxDepth:depth.integerValue maxNodes:maxNodes error:&error];
    if (root != nil) {
      acceptedDepth = depth.integerValue;
      break;
    }
    lastError = error ?: lastError;
    NSLog(@"ipu-runner: ax snapshot rejected at depth %ld: %@", (long)depth.integerValue, lastError);
    // IPC timeout is not a depth-limit rejection. Another request would
    // repeat work against the same unresponsive app.
    if ([lastError containsString:@"kAXErrorIPCTimeout"]) break;
  }
  if (root == nil) {
    return @{IPURTreeOkKey: @NO, IPURTreeErrorKey: lastError,
             IPURTreeBudgetExhaustedKey: @(expired()),
             IPURTreeTimedOutKey: @((BOOL)[lastError containsString:@"kAXErrorIPCTimeout"])};
  }
  if (rememberKey != nil && acceptedDepth < maxDepth) {
    @synchronized(IPURAcceptedDepths()) {
      IPURAcceptedDepths()[rememberKey] = @(acceptedDepth);
      IPURAcceptedDepthTimes()[rememberKey] = [NSDate date];
    }
  }

  IPURWalk walk = {.nodeCount = 0, .maxNodes = maxNodes, .truncated = NO, .includeElements = includeElements};
  NSMutableArray<IPURFrontier *> *leaves = [NSMutableArray array];
  NSMutableDictionary *rootNode = IPURSerialize(root, 0, &walk, leaves);
  if (rootNode == nil) {
    return @{IPURTreeOkKey: @NO, IPURTreeErrorKey: @"AX snapshot root could not be serialized"};
  }
  if (walk.nodeCount >= walk.maxNodes) walk.truncated = YES;

  // Re-root the same request at each depth-capped frontier: the depth limit is per request, so
  // this reaches content the app-rooted request could not, without a larger depth parameter.
  NSInteger calls = 0;
  NSMutableArray<IPURFrontier *> *frontiers = IPURCappedFrontiers(leaves ?: @[], acceptedDepth);
  while (frontiers.count > 0) {
    // A depth-one request can only return its root, so re-rooting cannot
    // establish whether this frontier has children. Keep coverage partial.
    if (expired() || acceptedDepth <= 1 || calls >= extensionCallLimit || walk.nodeCount >= maxNodes) {
      walk.truncated = YES;
      break;
    }
    IPURFrontier *frontier = frontiers.firstObject;
    [frontiers removeObjectAtIndex:0];
    id element = IPURKVC(frontier.snapshot, @"accessibilityElement");
    if (element == nil) { walk.truncated = YES; continue; }
    calls += 1;
    // The provider may count its root toward the cap; that root is already in
    // our tree. Request it in addition to the remaining serializable nodes.
    id subRoot = [self requestSnapshotForElement:element
                                        maxDepth:acceptedDepth
                                        maxNodes:maxNodes - walk.nodeCount + 1
                                           error:NULL];
    if (subRoot == nil) { walk.truncated = YES; continue; }
    NSMutableArray<IPURFrontier *> *subLeaves = [NSMutableArray array];
    NSMutableArray *children = [NSMutableArray array];
    for (id child in IPURChildren(subRoot)) {
      NSMutableDictionary *childNode = IPURSerialize(child, 1, &walk, subLeaves);
      if (childNode != nil) [children addObject:childNode];
      if (walk.nodeCount >= maxNodes) {
        walk.truncated = YES;
        break;
      }
    }
    if (children.count > 0) frontier.node[@"children"] = children;
    [frontiers addObjectsFromArray:IPURCappedFrontiers(subLeaves, acceptedDepth)];
  }

  return @{
    IPURTreeOkKey: @YES,
    IPURTreeRootKey: rootNode,
    IPURTreeNodeCountKey: @(walk.nodeCount),
    IPURTreeDepthKey: @(acceptedDepth),
    IPURTreeTruncatedKey: @(walk.truncated),
    IPURTreeExtensionCallsKey: @(calls),
    IPURTreeBudgetExhaustedKey: @(expired()),
  };
}

+ (NSDictionary<NSString *, id> *)runnerTreeForSnapshot:(id)snapshot maxNodes:(NSInteger)maxNodes
{
  return [self runnerTreeForSnapshot:snapshot maxNodes:maxNodes includeElements:NO];
}

+ (NSDictionary<NSString *, id> *)runnerTreeForSnapshot:(id)snapshot
                                            maxNodes:(NSInteger)maxNodes
                                     includeElements:(BOOL)includeElements
{
  IPURWalk walk = {.nodeCount = 0, .maxNodes = MAX(1, maxNodes), .truncated = NO, .includeElements = includeElements};
  NSMutableDictionary *rootNode = IPURSerialize(snapshot, 0, &walk, nil);
  if (rootNode == nil) {
    return @{IPURTreeOkKey: @NO, IPURTreeErrorKey: @"snapshot could not be serialized"};
  }
  if (walk.nodeCount >= walk.maxNodes) walk.truncated = YES;
  return @{
    IPURTreeOkKey: @YES,
    IPURTreeRootKey: rootNode,
    IPURTreeNodeCountKey: @(walk.nodeCount),
    IPURTreeDepthKey: @0,
    IPURTreeTruncatedKey: @(walk.truncated),
    IPURTreeExtensionCallsKey: @0,
  };
}

// MARK: - Event synthesis

static NSString *const IPURTextRecordClass = @"XCSynthesizedEventRecord";
static NSString *const IPURTextPathClass = @"XCPointerEventPath";
static NSString *const IPURTextRecordInit = @"initWithName:";
static NSString *const IPURTextPathInit = @"initForTextInput";
static NSString *const IPURTextPathType = @"typeText:atOffset:typingSpeed:shouldRedact:";
static NSString *const IPURRecordAddPath = @"addPointerEventPath:";
static NSString *const IPURRecordSynthesize = @"synthesizeWithError:";

+ (BOOL)eventSynthesisAvailable
{
  Class recordClass = NSClassFromString(@"XCSynthesizedEventRecord");
  Class pathClass = NSClassFromString(@"XCPointerEventPath");
  return recordClass != Nil && pathClass != Nil
    && [recordClass instancesRespondToSelector:NSSelectorFromString(IPURRecordSynthesize)]
    && [recordClass instancesRespondToSelector:NSSelectorFromString(IPURRecordAddPath)]
    && [pathClass instancesRespondToSelector:NSSelectorFromString(@"initForTouchAtPoint:offset:")]
    && [pathClass instancesRespondToSelector:NSSelectorFromString(@"moveToPoint:atOffset:")]
    && [pathClass instancesRespondToSelector:NSSelectorFromString(@"liftUpAtOffset:")]
    && ([recordClass instancesRespondToSelector:NSSelectorFromString(@"initWithName:displayID:interfaceOrientation:")]
        || [recordClass instancesRespondToSelector:NSSelectorFromString(@"initWithName:interfaceOrientation:")]);
}

/// UIInterfaceOrientation the touch points are given in: the interface orientation on screen, not
/// the physical device orientation (a phone lying on its side reads landscape while its UI stays
/// portrait); unknown falls back to portrait.
static long long IPURInterfaceOrientation(void)
{
  NSInteger orientation = 1;
  @try {
    orientation = [IPURBridge interfaceOrientation];
  } @catch (__unused NSException *exception) {
    orientation = 1;
  }
  return (orientation >= 1 && orientation <= 4) ? orientation : 1;
}

// Where synthesized touches spent their time since the last takeSynthesisTiming (main thread):
// the orientation read for the record, building the record, and synthesizeWithError: — the
// testmanagerd round trip that plays the events in real time (so it covers the scheduled hold) and
// answers once they were delivered. Hardware, iPhone 13 / iOS 27: Wait = Hold + ~220 ms for every
// hold tried (20, 50, 100, 200 ms); the orientation read and the build take under 1 ms, and a 10 ms
// implicit-confirmation interval did not shorten Wait, so the fixed part is testmanagerd's own.
static double IPURSynthOrientationMs, IPURSynthBuildMs, IPURSynthWaitMs, IPURSynthHoldMs;
static NSInteger IPURSynthCalls;

static double IPURNowMs(void)
{
  return CFAbsoluteTimeGetCurrent() * 1000.0;
}

+ (NSDictionary<NSString *, NSNumber *> *)takeSynthesisTiming
{
  NSDictionary *timing = IPURSynthCalls == 0 ? @{} : @{
    @"Orientation": @(IPURSynthOrientationMs),
    @"Build": @(IPURSynthBuildMs),
    @"Wait": @(IPURSynthWaitMs),
    @"Hold": @(IPURSynthHoldMs),
    @"Calls": @(IPURSynthCalls),
  };
  IPURSynthOrientationMs = IPURSynthBuildMs = IPURSynthWaitMs = IPURSynthHoldMs = 0;
  IPURSynthCalls = 0;
  return timing;
}

/// Runs synthesizeWithError: on a built record, timing it (and the record's last offset).
static BOOL IPURSynthesizeRecord(id record, NSError **error)
{
  SEL maximumOffset = NSSelectorFromString(@"maximumOffset");
  if ([record respondsToSelector:maximumOffset]) {
    IPURSynthHoldMs += ((double (*)(id, SEL))objc_msgSend)(record, maximumOffset) * 1000.0;
  }
  double started = IPURNowMs();
  BOOL ok = ((IPURMsgSendSynthesize)objc_msgSend)(record, NSSelectorFromString(IPURRecordSynthesize), error);
  IPURSynthWaitMs += IPURNowMs() - started;
  IPURSynthCalls += 1;
  return ok;
}

static unsigned long long IPURMainDisplayID(void)
{
  // Folding can change the target display without restarting XCTest.
  id screen = XCUIScreen.mainScreen;
  SEL selector = NSSelectorFromString(@"displayID");
  if (![screen respondsToSelector:selector]) return 0;
  return (unsigned long long)((IPURMsgSendLongLong)objc_msgSend)(screen, selector);
}

/// The interface orientation the touch paths being built are turned from (main thread; set per record).
static long long IPURTouchOrientation = 1;

static CGPoint IPURTouchPoint(CGPoint point)
{
  return IPURPortraitPoint(point, IPURTouchOrientation, [IPURBridge screenSizePoints]);
}

static NSString *IPURCreateGestureRecord(NSString *name, int pid, id *record)
{
  if (![IPURBridge eventSynthesisAvailable]) {
    return @"private XCTest event synthesis unavailable (XCSynthesizedEventRecord / XCPointerEventPath)";
  }
  Class recordClass = NSClassFromString(@"XCSynthesizedEventRecord");
  SEL displaySelector = NSSelectorFromString(@"initWithName:displayID:interfaceOrientation:");
  SEL orientationSelector = NSSelectorFromString(@"initWithName:interfaceOrientation:");
  double readStarted = IPURNowMs();
  IPURTouchOrientation = IPURInterfaceOrientation();
  IPURSynthOrientationMs += IPURNowMs() - readStarted;
  // The record takes portrait points: its orientation did not turn them on hardware (see
  // IPURPortraitPoint), so the paths below turn them and the record says portrait.
  long long orientation = 1;
  unsigned long long displayID = IPURMainDisplayID();
  id created = nil;
  if (displayID != 0 && [recordClass instancesRespondToSelector:displaySelector]) {
    created = ((IPURMsgSendInitRecordDisplay)objc_msgSend)(
      [recordClass alloc], displaySelector, name, displayID, orientation);
  } else if ([recordClass instancesRespondToSelector:orientationSelector]) {
    created = ((IPURMsgSendInitRecordOrientation)objc_msgSend)(
      [recordClass alloc], orientationSelector, name, orientation);
  } else {
    created = ((IPURMsgSendInitRecordDisplay)objc_msgSend)(
      [recordClass alloc], displaySelector, name, displayID, orientation);
  }
  if (created == nil) return @"private XCTest event synthesis failed: could not create event record";
  SEL targetSelector = NSSelectorFromString(@"setTargetProcessID:");
  if (pid > 0 && [created respondsToSelector:targetSelector]) {
    ((IPURMsgSendSetLongLong)objc_msgSend)(created, targetSelector, (long long)pid);
  }
  *record = created;
  return nil;
}

static id IPURNewTouchPath(CGPoint point, double offset)
{
  Class pathClass = NSClassFromString(@"XCPointerEventPath");
  return ((IPURMsgSendInitPath)objc_msgSend)(
    [pathClass alloc], NSSelectorFromString(@"initForTouchAtPoint:offset:"), IPURTouchPoint(point), offset);
}

static void IPURMove(id path, CGPoint point, double offset)
{
  ((IPURMsgSendPathMove)objc_msgSend)(path, NSSelectorFromString(@"moveToPoint:atOffset:"), IPURTouchPoint(point), offset);
}

static void IPURLift(id path, double offset)
{
  ((IPURMsgSendPathOffset)objc_msgSend)(path, NSSelectorFromString(@"liftUpAtOffset:"), offset);
}

static NSString *IPURSynthesize(id record, id path)
{
  ((IPURMsgSendAddPath)objc_msgSend)(record, NSSelectorFromString(IPURRecordAddPath), path);
  NSError *error = nil;
  [IPURBridge invalidateRequestCache];  // a touch can change the foreground app
  BOOL ok = IPURSynthesizeRecord(record, &error);
  if (!ok) {
    return [NSString stringWithFormat:@"private XCTest event synthesis failed: %@",
                                      error.localizedDescription ?: @"synthesizeWithError returned NO"];
  }
  return nil;
}

+ (BOOL)focusRecoveryAvailable
{
  @try {
    Class record = NSClassFromString(@"XCSynthesizedEventRecord");
    if (![self eventSynthesisAvailable] || ![record instancesRespondToSelector:NSSelectorFromString(@"setTargetProcessID:")]) return NO;
    return IPURPointHitTestAvailable([self axClient]);
  } @catch (__unused NSException *exception) { return NO; }
}

+ (nullable NSString *)synthesizeFocusTapForAXElement:(id)element atPoint:(CGPoint)point pid:(int)pid
                                    allowDispatch:(BOOL (NS_NOESCAPE ^)(void))allowDispatch
{
  return [self synthesizePasteFocusTap:element atPoint:point appPID:pid ownerPID:pid allowDispatch:allowDispatch];
}

+ (nullable NSString *)synthesizePasteFocusTap:(id)element atPoint:(CGPoint)point
    appPID:(int)pid ownerPID:(int)owner
    allowDispatch:(BOOL (NS_NOESCAPE ^)(void))allowDispatch
{
  @try {
    if (![self focusRecoveryAvailable]) return @"original focus hit-test or targeting unavailable; nothing was tapped";
    id record = nil;
    NSString *failure = IPURCreateGestureRecord(@"ipu-original-field-focus", pid, &record);
    if (failure != nil) return failure;
    id path = IPURNewTouchPath(point, 0.0);
    if (path == nil || pid <= 0 || owner <= 0 || [self pidForAXElement:element] != owner) {
      return @"original focus target unavailable; nothing was tapped";
    }
    IPURLift(path, 0.05);
    id client = [self axClient];
    SEL selector = NSSelectorFromString(@"hitTestElement:withPoint:error:");
    NSString *snapshotError = nil;
    id snapshot = [self requestSnapshotForElement:element maxDepth:1 maxNodes:1 error:&snapshotError];
    id snapshotAX = IPURKVC(snapshot, @"accessibilityElement");
    id type = IPURKVC(snapshot, @"elementType");
    if (snapshot == nil || snapshotAX == nil || ![snapshotAX isEqual:element]
        || ![type respondsToSelector:@selector(integerValue)]
        || ![@[@(XCUIElementTypeTextField), @(XCUIElementTypeSearchField), @(XCUIElementTypeTextView)] containsObject:type]
        || ![IPURKVC(snapshot, @"enabled") boolValue]) {
      return @"original focus snapshot changed or unavailable; nothing was tapped";
    }
    // Clearing can install a new sibling/overlay. Refresh the application
    // hierarchy, not only the retained leaf, before asking who owns this point.
    id application = [self activeApplicationElementForPID:pid];
    NSString *applicationError = nil;
    id applicationSnapshot = application == nil ? nil : [self requestSnapshotForElement:application
      maxDepth:8 maxNodes:128 error:&applicationError];
    if (applicationSnapshot == nil || [self pidForAXElement:application] != pid) {
      return @"original focus application snapshot unavailable; nothing was tapped";
    }
    NSError *error = nil;
    id hit = ((IPURMsgSendHitTestSnapshot)objc_msgSend)(client, selector, applicationSnapshot, point, &error);
    if (error != nil || hit == nil || [self pidForAXElement:hit] != owner || ![hit isEqual:element]) {
      return @"original focus target occluded or changed; nothing was tapped";
    }
    if (!allowDispatch()) return @"original focus binding or scene changed; nothing was tapped";
    return IPURSynthesize(record, path);
  } @catch (__unused NSException *exception) {
    return @"original focus hit-test or synthesis raised; inspect original field";
  }
}

+ (nullable NSString *)synthesizeTapAt:(CGPoint)point pid:(int)pid
{
  return [self synthesizeLongPressAt:point duration:0.05 pid:pid name:@"ipu-tap"];
}

+ (nullable NSString *)synthesizeLongPressAt:(CGPoint)point duration:(NSTimeInterval)duration pid:(int)pid
{
  return [self synthesizeLongPressAt:point duration:duration pid:pid name:@"ipu-longpress"];
}

+ (nullable NSString *)synthesizeLongPressAt:(CGPoint)point
                                    duration:(NSTimeInterval)duration
                                         pid:(int)pid
                                        name:(NSString *)name
{
  @try {
    id record = nil;
    NSString *error = IPURCreateGestureRecord(name, pid, &record);
    if (error != nil) return error;
    id path = IPURNewTouchPath(point, 0.0);
    if (path == nil) return @"private XCTest event synthesis failed: could not create pointer path";
    IPURLift(path, MAX(0.01, duration));
    return IPURSynthesize(record, path);
  } @catch (NSException *exception) {
    return [NSString stringWithFormat:@"%@: %@", exception.name, exception.reason];
  }
}

+ (nullable NSString *)synthesizeDragFrom:(CGPoint)start
                                       to:(CGPoint)end
                                 duration:(NSTimeInterval)duration
                                      pid:(int)pid
{
  @try {
    id record = nil;
    NSString *error = IPURCreateGestureRecord(@"ipu-drag", pid, &record);
    if (error != nil) return error;
    id path = IPURNewTouchPath(start, 0.0);
    if (path == nil) return @"private XCTest event synthesis failed: could not create pointer path";
    duration = MAX(0.05, duration);
    // XCTest interpolates the segment. Sub-frame samples can shorten its
    // playback time (covered by the simulator touch-receiver fixture).
    IPURMove(path, end, duration);
    IPURLift(path, duration);
    return IPURSynthesize(record, path);
  } @catch (NSException *exception) {
    return [NSString stringWithFormat:@"%@: %@", exception.name, exception.reason];
  }
}

+ (BOOL)textSynthesisAvailable
{
  @try {
    Class recordClass = NSClassFromString(IPURTextRecordClass);
    Class pathClass = NSClassFromString(IPURTextPathClass);
    return recordClass != Nil && pathClass != Nil
        && [recordClass instancesRespondToSelector:NSSelectorFromString(IPURTextRecordInit)]
        && [recordClass instancesRespondToSelector:NSSelectorFromString(IPURRecordAddPath)]
        && [recordClass instancesRespondToSelector:NSSelectorFromString(IPURRecordSynthesize)]
        && [pathClass instancesRespondToSelector:NSSelectorFromString(IPURTextPathInit)]
        && [pathClass instancesRespondToSelector:NSSelectorFromString(IPURTextPathType)];
  } @catch (__unused NSException *exception) {
    return NO;
  }
}

+ (nullable NSString *)synthesizeText:(NSString *)text
                  charactersPerSecond:(NSUInteger)charactersPerSecond
                                  pid:(int)pid
{
  @try {
    Class recordClass = NSClassFromString(IPURTextRecordClass);
    Class pathClass = NSClassFromString(IPURTextPathClass);
    SEL initRecord = NSSelectorFromString(IPURTextRecordInit);
    SEL initPath = NSSelectorFromString(IPURTextPathInit);
    SEL typeText = NSSelectorFromString(IPURTextPathType);
    if (![self textSynthesisAvailable]) {
      return @"private XCTest text synthesis unavailable";
    }
    id record = ((IPURMsgSendInitRecordName)objc_msgSend)([recordClass alloc], initRecord, @"ipu-type");
    id path = ((IPURMsgSendObject)objc_msgSend)([pathClass alloc], initPath);
    if (record == nil || path == nil) return @"private XCTest text synthesis failed: could not create text event";
    SEL targetSelector = NSSelectorFromString(@"setTargetProcessID:");
    if (pid > 0) {
      if (![record respondsToSelector:targetSelector]) {
        return @"targeted text synthesis unavailable: missing process selector";
      }
      ((IPURMsgSendSetLongLong)objc_msgSend)(record, targetSelector, (long long)pid);
    }
    ((IPURMsgSendTypeText)objc_msgSend)(
      path, typeText, text, 0.0, (unsigned long long)(charactersPerSecond > 0 ? charactersPerSecond : 60), NO);
    return IPURSynthesize(record, path);
  } @catch (NSException *exception) {
    return [NSString stringWithFormat:@"%@: %@", exception.name, exception.reason];
  }
}

+ (nullable NSString *)synthesizeTouchPaths:(NSArray<NSArray<NSDictionary<NSString *, id> *> *> *)paths
                                       name:(NSString *)name
{
  if (paths.count == 0) return @"no touch paths to synthesize";
  @try {
    double buildStarted = IPURNowMs();
    id record = nil;
    NSString *error = IPURCreateGestureRecord(name, 0, &record);
    if (error != nil) return error;
    for (NSArray<NSDictionary<NSString *, id> *> *steps in paths) {
      NSDictionary *first = steps.firstObject;
      if (first == nil || ![first[@"type"] isEqual:@"down"]) {
        return @"touch path must start with a down step";
      }
      double lastOffset = [first[@"t"] doubleValue];
      id path = IPURNewTouchPath(CGPointMake([first[@"x"] doubleValue], [first[@"y"] doubleValue]), lastOffset);
      if (path == nil) return @"private XCTest event synthesis failed: could not create pointer path";
      BOOL lifted = NO;
      for (NSUInteger index = 1; index < steps.count && !lifted; index++) {
        NSDictionary *step = steps[index];
        double offset = MAX(lastOffset, [step[@"t"] doubleValue]);
        if ([step[@"type"] isEqual:@"move"]) {
          IPURMove(path, CGPointMake([step[@"x"] doubleValue], [step[@"y"] doubleValue]), offset);
        } else if ([step[@"type"] isEqual:@"up"]) {
          IPURLift(path, offset);
          lifted = YES;
        } else {
          return [NSString stringWithFormat:@"unsupported touch step type %@", step[@"type"]];
        }
        lastOffset = offset;
      }
      if (!lifted) IPURLift(path, lastOffset + 0.01);
      ((IPURMsgSendAddPath)objc_msgSend)(record, NSSelectorFromString(@"addPointerEventPath:"), path);
    }
    NSError *synthesisError = nil;
    IPURSynthBuildMs += IPURNowMs() - buildStarted;
    [IPURBridge invalidateRequestCache];  // a touch can change the foreground app
    BOOL ok = IPURSynthesizeRecord(record, &synthesisError);
    if (!ok) {
      return [NSString stringWithFormat:@"private XCTest event synthesis failed: %@",
                                        synthesisError.localizedDescription ?: @"synthesizeWithError returned NO"];
    }
    return nil;
  } @catch (NSException *exception) {
    return [NSString stringWithFormat:@"%@: %@", exception.name, exception.reason];
  }
}

// MARK: - Screen capture

static id IPURImageEncoding(NSString *uti, double quality)
{
  Class encodingClass = NSClassFromString(@"XCTImageEncoding");
  SEL initSelector = NSSelectorFromString(@"initWithUniformTypeIdentifier:compressionQuality:");
  if (encodingClass == Nil || ![encodingClass instancesRespondToSelector:initSelector]) return nil;
  return ((id (*)(id, SEL, NSString *, double))objc_msgSend)(
    [encodingClass alloc], initSelector, uti, quality);
}

static id IPURJPEGEncoding(double quality)
{
  return IPURImageEncoding(@"public.jpeg", quality);
}

/// XCTImage / XCUIScreenshot → its encoded bytes.
static NSData *IPURImageData(id image)
{
  if (image == nil) return nil;
  id data = IPURObject(image, @"data");
  if ([data isKindOfClass:NSData.class]) return data;
  return nil;
}

static NSData *IPURCaptureViaRequest(id encoding, NSString **error)
{
  id dataSource = IPURObject(XCUIDevice.sharedDevice, @"screenDataSource");
  SEL requestSelector = NSSelectorFromString(@"requestScreenshotWithRequest:withReply:");
  Class requestClass = NSClassFromString(@"XCTScreenshotRequest");
  SEL initSelector = NSSelectorFromString(@"initWithScreenID:rect:encoding:options:");
  // iOS 15/16 XCTest has the initializer without `options:`.
  SEL legacyInitSelector = NSSelectorFromString(@"initWithScreenID:rect:encoding:");
  BOOL hasOptions = requestClass != Nil && [requestClass instancesRespondToSelector:initSelector];
  BOOL hasLegacy = requestClass != Nil && [requestClass instancesRespondToSelector:legacyInitSelector];
  if (dataSource == nil || ![dataSource respondsToSelector:requestSelector] || (!hasOptions && !hasLegacy)) {
    if (error) *error = @"screenshot request API unavailable";
    return nil;
  }
  long long screenID = (long long)IPURMainDisplayID();
  id request = hasOptions
    ? ((id (*)(id, SEL, long long, CGRect, id, unsigned long long))objc_msgSend)(
        [requestClass alloc], initSelector, screenID, CGRectNull, encoding, 0ULL)
    : ((id (*)(id, SEL, long long, CGRect, id))objc_msgSend)(
        [requestClass alloc], legacyInitSelector, screenID, CGRectNull, encoding);
  if (request == nil) {
    if (error) *error = @"could not build XCTScreenshotRequest";
    return nil;
  }
  __block NSData *result = nil;
  __block NSString *failure = nil;
  dispatch_semaphore_t done = dispatch_semaphore_create(0);
  void (^reply)(id, NSError *) = ^(id image, NSError *replyError) {
    result = IPURImageData(image);
    if (result == nil) failure = replyError.localizedDescription ?: @"screenshot reply carried no data";
    dispatch_semaphore_signal(done);
  };
  ((void (*)(id, SEL, id, id))objc_msgSend)(dataSource, requestSelector, request, reply);
  if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC))) != 0) {
    if (error) *error = @"screenshot request timed out";
    return nil;
  }
  if (result == nil && error) *error = failure;
  return result;
}

static NSData *IPURCaptureViaEncoding(id encoding, NSString **error)
{
  id screen = XCUIScreen.mainScreen;
  SEL selector = NSSelectorFromString(@"screenshotWithEncoding:options:");
  // iOS 15/16 XCTest has the variant without `options:`.
  SEL legacySelector = NSSelectorFromString(@"screenshotWithEncoding:");
  id screenshot = nil;
  if ([screen respondsToSelector:selector]) {
    screenshot = ((id (*)(id, SEL, id, unsigned long long))objc_msgSend)(screen, selector, encoding, 0ULL);
  } else if ([screen respondsToSelector:legacySelector]) {
    screenshot = ((id (*)(id, SEL, id))objc_msgSend)(screen, legacySelector, encoding);
  } else {
    if (error) *error = @"XCUIScreen screenshotWithEncoding: unavailable";
    return nil;
  }
  NSData *data = IPURImageData(IPURObject(screenshot, @"internalImage"));
  if (data == nil && error) *error = @"encoded screenshot carried no data";
  return data;
}

/// Downscales and/or re-encodes as JPEG with ImageIO. `scale` 1 with `reencode` NO returns the
/// input untouched.
static NSData *IPURJPEGTranscode(NSData *input, double scale, double quality, BOOL reencode)
{
  if (input == nil) return nil;
  if (scale >= 0.999 && !reencode) return input;
  CGImageSourceRef source = CGImageSourceCreateWithData((__bridge CFDataRef)input, NULL);
  if (source == NULL) return nil;
  CGImageRef image = NULL;
  if (scale < 0.999) {
    NSDictionary *properties = CFBridgingRelease(CGImageSourceCopyPropertiesAtIndex(source, 0, NULL));
    double width = [properties[(id)kCGImagePropertyPixelWidth] doubleValue];
    double height = [properties[(id)kCGImagePropertyPixelHeight] doubleValue];
    NSUInteger maxPixels = (NSUInteger)MAX(16.0, round(MAX(width, height) * scale));
    NSDictionary *options = @{
      (id)kCGImageSourceCreateThumbnailFromImageAlways: @YES,
      (id)kCGImageSourceThumbnailMaxPixelSize: @(maxPixels),
      (id)kCGImageSourceCreateThumbnailWithTransform: @YES,
      (id)kCGImageSourceShouldCacheImmediately: @YES,
    };
    image = CGImageSourceCreateThumbnailAtIndex(source, 0, (__bridge CFDictionaryRef)options);
  } else {
    image = CGImageSourceCreateImageAtIndex(source, 0, NULL);
  }
  CFRelease(source);
  if (image == NULL) return nil;
  NSMutableData *output = [NSMutableData data];
  CGImageDestinationRef destination =
    CGImageDestinationCreateWithData((__bridge CFMutableDataRef)output, CFSTR("public.jpeg"), 1, NULL);
  if (destination == NULL) {
    CGImageRelease(image);
    return nil;
  }
  NSDictionary *properties = @{(id)kCGImageDestinationLossyCompressionQuality: @(quality)};
  CGImageDestinationAddImage(destination, image, (__bridge CFDictionaryRef)properties);
  BOOL ok = CGImageDestinationFinalize(destination);
  CFRelease(destination);
  CGImageRelease(image);
  return ok ? output : nil;
}

+ (nullable NSData *)jpegScreenshotWithQuality:(double)quality
                                         scale:(double)scale
                                          path:(NSString *_Nullable *_Nullable)path
                                         error:(NSString *_Nullable *_Nullable)error
{
  quality = MIN(1.0, MAX(0.01, quality));
  scale = (scale <= 0 || scale > 1) ? 1.0 : scale;
  // Paths that failed once are not retried on every frame.
  static atomic_bool requestBroken = false;
  static atomic_bool encodingBroken = false;
  NSString *lastError = nil;
  @try {
    id encoding = IPURJPEGEncoding(quality);
    if (encoding != nil && !atomic_load(&requestBroken)) {
      NSString *failure = nil;
      NSData *jpeg = IPURCaptureViaRequest(encoding, &failure);
      if (jpeg != nil) {
        if (path) *path = @"request";
        return IPURJPEGTranscode(jpeg, scale, quality, NO);
      }
      // A timeout is transient (testmanagerd busy, a reply routed through a busy main thread);
      // anything else means the path does not work here.
      if ([failure isEqualToString:@"screenshot request timed out"]) {
        NSLog(@"ipu-runner: screenshot request timed out; using the next path for this frame");
      } else {
        NSLog(@"ipu-runner: screenshot request path failed, not retrying it: %@", failure);
        atomic_store(&requestBroken, true);
      }
      lastError = failure;
    }
    if (encoding != nil && !atomic_load(&encodingBroken)) {
      NSString *failure = nil;
      NSData *jpeg = IPURCaptureViaEncoding(encoding, &failure);
      if (jpeg != nil) {
        if (path) *path = @"encoding";
        return IPURJPEGTranscode(jpeg, scale, quality, NO);
      }
      NSLog(@"ipu-runner: screenshot encoding path failed, not retrying it: %@", failure);
      atomic_store(&encodingBroken, true);
      lastError = failure;
    }
    NSData *png = XCUIScreen.mainScreen.screenshot.PNGRepresentation;
    NSData *jpeg = IPURJPEGTranscode(png, scale, quality, YES);
    if (jpeg != nil) {
      if (path) *path = @"public";
      return jpeg;
    }
    lastError = @"public screenshot could not be encoded";
  } @catch (NSException *exception) {
    lastError = [NSString stringWithFormat:@"%@: %@", exception.name, exception.reason];
  }
  if (error) *error = lastError;
  return nil;
}

/// Encoded screenshot bytes (JPEG, or PNG on the public path) → one decoded image no larger than
/// `scale` of full size.
static CGImageRef IPURDecodeScaled(NSData *input, double scale) CF_RETURNS_RETAINED
{
  if (input == nil) return NULL;
  CGImageSourceRef source = CGImageSourceCreateWithData((__bridge CFDataRef)input, NULL);
  if (source == NULL) return NULL;
  CGImageRef image = NULL;
  if (scale < 0.999) {
    NSDictionary *properties = CFBridgingRelease(CGImageSourceCopyPropertiesAtIndex(source, 0, NULL));
    double width = [properties[(id)kCGImagePropertyPixelWidth] doubleValue];
    double height = [properties[(id)kCGImagePropertyPixelHeight] doubleValue];
    NSUInteger maxPixels = (NSUInteger)MAX(16.0, round(MAX(width, height) * scale));
    NSDictionary *options = @{
      (id)kCGImageSourceCreateThumbnailFromImageAlways: @YES,
      (id)kCGImageSourceThumbnailMaxPixelSize: @(maxPixels),
      (id)kCGImageSourceCreateThumbnailWithTransform: @YES,
      (id)kCGImageSourceShouldCacheImmediately: @YES,
    };
    image = CGImageSourceCreateThumbnailAtIndex(source, 0, (__bridge CFDictionaryRef)options);
  } else {
    NSDictionary *options = @{(id)kCGImageSourceShouldCacheImmediately: @YES};
    image = CGImageSourceCreateImageAtIndex(source, 0, (__bridge CFDictionaryRef)options);
  }
  CFRelease(source);
  return image;
}

+ (nullable NSData *)screenCaptureWithQuality:(double)quality
                                         path:(NSString *_Nullable *_Nullable)path
                                        error:(NSString *_Nullable *_Nullable)error
{
  quality = MIN(1.0, MAX(0.01, quality));
  static atomic_bool requestBroken = false;
  static atomic_bool encodingBroken = false;
  NSString *lastError = nil;
  @try {
    id encoding = IPURJPEGEncoding(quality);
    if (encoding != nil && !atomic_load(&requestBroken)) {
      NSString *failure = nil;
      NSData *jpeg = IPURCaptureViaRequest(encoding, &failure);
      if (jpeg != nil) {
        if (path) *path = @"request";
        return jpeg;
      }
      if (![failure isEqualToString:@"screenshot request timed out"]) {
        atomic_store(&requestBroken, true);
      }
      lastError = failure;
    }
    if (encoding != nil && !atomic_load(&encodingBroken)) {
      NSString *failure = nil;
      NSData *jpeg = IPURCaptureViaEncoding(encoding, &failure);
      if (jpeg != nil) {
        if (path) *path = @"encoding";
        return jpeg;
      }
      atomic_store(&encodingBroken, true);
      lastError = failure;
    }
    NSData *png = XCUIScreen.mainScreen.screenshot.PNGRepresentation;
    if (png != nil) {
      if (path) *path = @"public";
      return png;
    }
    lastError = @"public screenshot returned no data";
  } @catch (NSException *exception) {
    lastError = [NSString stringWithFormat:@"%@: %@", exception.name, exception.reason];
  }
  if (error) *error = lastError;
  return nil;
}

+ (nullable NSData *)requestedPNGScreenshotWithError:(NSString *_Nullable *_Nullable)error
{
  @try {
    id encoding = IPURImageEncoding(@"public.png", 1.0);
    if (encoding == nil) {
      if (error) *error = @"XCTImageEncoding unavailable";
      return nil;
    }
    NSData *data = IPURCaptureViaRequest(encoding, error);
    static const uint8_t pngMagic[4] = {0x89, 'P', 'N', 'G'};
    if (data != nil && (data.length < 4 || memcmp(data.bytes, pngMagic, 4) != 0)) {
      if (error) *error = @"screenshot request did not return PNG";
      return nil;
    }
    return data;
  } @catch (NSException *exception) {
    if (error) *error = [NSString stringWithFormat:@"%@: %@", exception.name, exception.reason];
    return nil;
  }
}

+ (nullable NSData *)sizedScreenshotWithMaxSide:(NSUInteger)maxSide
                                            png:(BOOL)png
                                        quality:(double)quality
                                           info:(NSDictionary<NSString *, NSNumber *> *_Nullable *_Nullable)info
                                          error:(NSString *_Nullable *_Nullable)error
{
  NSString *failure = nil;
  NSData *capture = nil;
  if (png) {
    capture = [self requestedPNGScreenshotWithError:&failure];
  } else {
    // A capture that is about to be shrunk is taken at high quality, so the one lossy pass that
    // matters is the final encode at `quality`.
    capture = [self screenCaptureWithQuality:(maxSide > 0 ? MAX(quality, 0.9) : quality)
                                        path:NULL
                                       error:&failure];
  }
  if (capture == nil) {
    if (error) *error = failure ?: @"screen capture failed";
    return nil;
  }
  NSData *output = [self fitImage:capture maxSide:maxSide png:png quality:quality info:info];
  if (output == nil && error) *error = @"the capture could not be resized";
  return output;
}

+ (nullable NSData *)fitImage:(NSData *)data
                      maxSide:(NSUInteger)maxSide
                          png:(BOOL)png
                      quality:(double)quality
                         info:(NSDictionary<NSString *, NSNumber *> *_Nullable *_Nullable)info
{
  IPURImageInfo fitted = {0};
  NSData *output = nil;
  @autoreleasepool {
    output = IPURFitImage(data, maxSide, png, quality, &fitted);
  }
  if (output != nil && info) *info = IPURImageInfoDictionary(fitted);
  return output;
}

+ (nullable CGImageRef)decodeScreenCapture:(NSData *)data scale:(double)scale
{
  scale = (scale <= 0 || scale > 1) ? 1.0 : scale;
  return IPURDecodeScaled(data, scale);
}

+ (nullable CGImageRef)screenImageWithQuality:(double)quality
                                        scale:(double)scale
                                         path:(NSString *_Nullable *_Nullable)path
                                        error:(NSString *_Nullable *_Nullable)error
{
  NSData *capture = [self screenCaptureWithQuality:quality path:path error:error];
  if (capture == nil) return NULL;
  CGImageRef image = [self decodeScreenCapture:capture scale:scale];
  if (image == NULL && error) *error = @"screenshot could not be decoded";
  return image;
}

+ (nullable NSData *)grayScreenWithMaxSide:(NSUInteger)maxSide
                                     width:(NSUInteger *)width
                                    height:(NSUInteger *)height
                                     error:(NSString *_Nullable *_Nullable)error
{
  maxSide = MAX((NSUInteger)16, MIN((NSUInteger)512, maxSide));
  NSString *failure = nil;
  NSData *jpeg = [self jpegScreenshotWithQuality:0.5 scale:1.0 path:NULL error:&failure];
  if (jpeg == nil) {
    if (error) *error = failure ?: @"screen capture failed";
    return nil;
  }
  CGImageSourceRef source = CGImageSourceCreateWithData((__bridge CFDataRef)jpeg, NULL);
  if (source == NULL) {
    if (error) *error = @"capture could not be decoded";
    return nil;
  }
  NSDictionary *options = @{
    (id)kCGImageSourceCreateThumbnailFromImageAlways: @YES,
    (id)kCGImageSourceThumbnailMaxPixelSize: @(maxSide),
    (id)kCGImageSourceCreateThumbnailWithTransform: @YES,
  };
  CGImageRef image = CGImageSourceCreateThumbnailAtIndex(source, 0, (__bridge CFDictionaryRef)options);
  CFRelease(source);
  if (image == NULL) {
    if (error) *error = @"capture thumbnail failed";
    return nil;
  }
  size_t w = CGImageGetWidth(image), h = CGImageGetHeight(image);
  NSMutableData *pixels = [NSMutableData dataWithLength:w * h];
  CGColorSpaceRef gray = CGColorSpaceCreateDeviceGray();
  CGContextRef context = CGBitmapContextCreate(pixels.mutableBytes, w, h, 8, w, gray, kCGImageAlphaNone);
  CGColorSpaceRelease(gray);
  if (context == NULL) {
    CGImageRelease(image);
    if (error) *error = @"grayscale context failed";
    return nil;
  }
  CGContextDrawImage(context, CGRectMake(0, 0, w, h), image);
  CGContextRelease(context);
  CGImageRelease(image);
  if (width) *width = w;
  if (height) *height = h;
  return pixels;
}

// MARK: - Device

+ (BOOL)isScreenLocked:(BOOL *)known
{
  // The same SpringBoardServices calls runner's fb_isScreenLocked makes.
  typedef mach_port_t (*IPURServerPort)(void);
  typedef void (*IPURLockStatus)(mach_port_t, BOOL *, BOOL *);
  static IPURServerPort serverPort;
  static IPURLockStatus lockStatus;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    void *handle = dlopen(
      "/System/Library/PrivateFrameworks/SpringBoardServices.framework/SpringBoardServices", RTLD_LAZY);
    if (handle != NULL) {
      serverPort = (IPURServerPort)dlsym(handle, "SBSSpringBoardServerPort");
      lockStatus = (IPURLockStatus)dlsym(handle, "SBGetScreenLockStatus");
    }
  });
  if (serverPort == NULL || lockStatus == NULL) {
    if (known != NULL) *known = NO;
    return NO;
  }
  BOOL locked = NO;
  BOOL passcodeEnabled = NO;
  lockStatus(serverPort(), &locked, &passcodeEnabled);
  if (known != NULL) *known = YES;
  return locked;
}

+ (nullable NSString *)pressLockButton
{
  SEL selector = NSSelectorFromString(@"pressLockButton");
  if (![XCUIDevice.sharedDevice respondsToSelector:selector]) {
    return @"XCUIDevice pressLockButton is unavailable";
  }
  @try {
    ((void (*)(id, SEL))objc_msgSend)(XCUIDevice.sharedDevice, selector);
    return nil;
  } @catch (NSException *exception) {
    return [NSString stringWithFormat:@"%@: %@", exception.name, exception.reason];
  }
}

+ (nullable NSDictionary<NSString *, NSNumber *> *)screenLockStatus
{
  typedef mach_port_t (*IPURServerPort)(void);
  typedef void (*IPURLockStatus)(mach_port_t, BOOL *, BOOL *);
  void *handle = dlopen(
    "/System/Library/PrivateFrameworks/SpringBoardServices.framework/SpringBoardServices", RTLD_LAZY);
  if (handle == NULL) return nil;
  IPURServerPort serverPort = (IPURServerPort)dlsym(handle, "SBSSpringBoardServerPort");
  IPURLockStatus lockStatus = (IPURLockStatus)dlsym(handle, "SBGetScreenLockStatus");
  if (serverPort == NULL || lockStatus == NULL) return nil;
  BOOL locked = NO;
  BOOL passcodeEnabled = NO;
  lockStatus(serverPort(), &locked, &passcodeEnabled);
  return @{@"locked": @(locked), @"passcodeEnabled": @(passcodeEnabled)};
}

+ (nullable NSDictionary<NSString *, id> *)autoLockSetting
{
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    dlopen("/System/Library/PrivateFrameworks/ManagedConfiguration.framework/ManagedConfiguration",
           RTLD_LAZY);
  });
  Class connectionClass = NSClassFromString(@"MCProfileConnection");
  SEL shared = NSSelectorFromString(@"sharedConnection");
  SEL effective = NSSelectorFromString(@"effectiveValueForSetting:");
  if (connectionClass == Nil || ![connectionClass respondsToSelector:shared]) return nil;
  id value = nil;
  @try {
    id connection = ((id (*)(id, SEL))objc_msgSend)(connectionClass, shared);
    if (![connection respondsToSelector:effective]) return nil;
    value = ((id (*)(id, SEL, id))objc_msgSend)(connection, effective, @"maxInactivity");
  } @catch (NSException *exception) {
    return nil;
  }
  if (![value isKindOfClass:[NSNumber class]]) return nil;
  NSInteger secs = [(NSNumber *)value integerValue];
  // "Never" is stored as INT_MAX; anything beyond a day is no Auto-Lock a phone offers.
  BOOL never = secs <= 0 || secs >= 86400;
  return @{@"secs": @(secs), @"never": @(never)};
}

// Availability is a metadata check only: status/session discovery never takes a photo.
+ (BOOL)systemScreenshotAvailable
{
  @try {
    Class eventClass = NSClassFromString(@"XCDeviceEvent");
    NSMethodSignature *factory = [eventClass methodSignatureForSelector:NSSelectorFromString(@"deviceEventWithPage:usage:duration:")];
    NSMethodSignature *dispatch = [XCUIDevice.sharedDevice methodSignatureForSelector:NSSelectorFromString(@"performDeviceEvent:error:")];
    if (factory.numberOfArguments != 5 || dispatch.numberOfArguments != 4) return NO;
    BOOL unsigned32 = strcmp([factory getArgumentTypeAtIndex:2],"I") == 0 && strcmp([factory getArgumentTypeAtIndex:3],"I") == 0;
    BOOL unsigned64 = strcmp([factory getArgumentTypeAtIndex:2],"Q") == 0 && strcmp([factory getArgumentTypeAtIndex:3],"Q") == 0;
    return factory.methodReturnType[0] == '@' && (unsigned32 || unsigned64) &&
      [factory getArgumentTypeAtIndex:4][0] == 'd' &&
      (dispatch.methodReturnType[0] == 'B' || dispatch.methodReturnType[0] == 'c') &&
      [dispatch getArgumentTypeAtIndex:2][0] == '@' && strcmp([dispatch getArgumentTypeAtIndex:3],"^@") == 0;
  } @catch (__unused NSException *exception) { return NO; }
}

+ (NSDictionary *)requestSystemScreenshot
{
  BOOL invoked = NO;
  @try {
    if (![self systemScreenshotAvailable])
      return @{@"invoked":@NO,@"acknowledged":@NO,@"saved_verified":@NO,@"reason":@"system capture event ABI unavailable"};
    Class eventClass = NSClassFromString(@"XCDeviceEvent");
    SEL make = NSSelectorFromString(@"deviceEventWithPage:usage:duration:");
    SEL perform = NSSelectorFromString(@"performDeviceEvent:error:");
    BOOL unsigned64 = strcmp([[eventClass methodSignatureForSelector:make] getArgumentTypeAtIndex:2],"Q") == 0;
    // Consumer Snapshot requests a capture. ACK never proves Photos persistence.
    id event = unsigned64
      ? ((id (*)(id,SEL,unsigned long long,unsigned long long,double))objc_msgSend)(eventClass,make,0x0C,0x65,0.005)
      : ((id (*)(id,SEL,unsigned int,unsigned int,double))objc_msgSend)(eventClass,make,0x0C,0x65,0.005);
    if (event == nil) return @{@"invoked":@NO,@"acknowledged":@NO,@"saved_verified":@NO,@"reason":@"system capture event unavailable"};
    NSError *error = nil;
    invoked = YES;
    BOOL ok = ((BOOL (*)(id,SEL,id,NSError **))objc_msgSend)(XCUIDevice.sharedDevice,perform,event,&error);
    return @{@"invoked":@YES,@"acknowledged":(ok && error == nil ? @YES : @NO),
      @"saved_verified":@NO,@"error_domain":error.domain ?: @"",@"error_code":@(error.code)};
  } @catch (NSException *exception) {
    return @{@"invoked":(invoked ? @YES : @NO),@"acknowledged":@NO,
      @"saved_verified":@NO,@"reason":@"system capture exception",@"exception":exception.name};
  }
}

+ (nullable NSString *)resetIdleTimer
{
  // Measured on an iPhone 13 / iOS 27 with Auto-Lock at 30 s: F13 every 10 s kept the phone
  // awake for minutes, did not wake a dark (locked) screen, and left the foreground UI and an
  // open software keyboard (and the text in its field) untouched. Each press returns in ~0.25 s.
  // Ruled out on the same phone: IOPMAssertionDeclareUserActivity, a PreventUserIdleDisplaySleep
  // assertion and UIApplication.idleTimerDisabled in the runner (Auto-Lock fired anyway); a touch
  // aimed at the runner's own pid (it landed in the foreground app); consumer usage 0 (it holds
  // off Auto-Lock too, but XCTest waits 5 s for a confirmation it never gets and refuses every
  // tap meanwhile: "only one gesture can be performed at a time").
  static const unsigned int kKeyboardPage = 0x07;
  static const unsigned int kF13 = 0x68;
  Class eventClass = NSClassFromString(@"XCDeviceEvent");
  SEL make = NSSelectorFromString(@"deviceEventWithPage:usage:duration:");
  SEL perform = NSSelectorFromString(@"performDeviceEvent:error:");
  if (eventClass == Nil || ![eventClass respondsToSelector:make]
      || ![XCUIDevice.sharedDevice respondsToSelector:perform]) {
    return @"XCDeviceEvent / XCUIDevice performDeviceEvent:error: is unavailable";
  }
  @try {
    id event = ((id (*)(id, SEL, unsigned int, unsigned int, double))objc_msgSend)(
      eventClass, make, kKeyboardPage, kF13, 0.005);
    if (event == nil) return @"XCDeviceEvent could not be created";
    NSError *error = nil;
    BOOL ok = ((BOOL (*)(id, SEL, id, NSError **))objc_msgSend)(XCUIDevice.sharedDevice, perform, event, &error);
    if (ok) return nil;
    return error.localizedDescription ?: @"performDeviceEvent:error: returned NO";
  } @catch (NSException *exception) {
    return [NSString stringWithFormat:@"%@: %@", exception.name, exception.reason];
  }
}

@end
