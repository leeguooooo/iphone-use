#!/usr/bin/env python3
"""Execute the production AX timeout configurator with synthetic ABI/runtime cases."""
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
src = (ROOT/'runner/IPhoneUseRunner/IPhoneUseRunnerUITests/IPURBridge.m').read_text()
method = src[src.index('+ (NSDictionary<NSString *, id> *)configureAXTimeout:'):src.index('// MARK: - Small runtime helpers')]
fixture = r'''
#import <Foundation/Foundation.h>
#import <objc/message.h>
#import <math.h>
static int mode=0,remoteCalls=0,setCalls=0;
static double current=60;
static double Get(void) { return mode==6 || (mode==9 && setCalls) ? NAN : current; }
static void Set(double x) { setCalls++;if(mode==8)[NSException raise:@"fixture" format:@"setter failed"];current=x; }
static void *Symbol(void *handle,const char *name) {
 if(mode==0)return NULL;
 return strcmp(name,"_XCTAXIPCTimeout")==0 ? (void *)&Get : (void *)&Set;
}
#define dlsym Symbol
#define RTLD_DEFAULT NULL
@interface Good:NSObject
- (BOOL)_setAXTimeout:(double)seconds error:(NSError **)error;
@end
@implementation Good
- (BOOL)_setAXTimeout:(double)seconds error:(NSError **)error { remoteCalls++;return mode!=4; }
@end
@interface Bad:NSObject
- (long)_setAXTimeout:(double)seconds error:(NSError **)error;
@end
@implementation Bad
- (long)_setAXTimeout:(double)seconds error:(NSError **)error { abort(); }
@end
@interface BadPointer:NSObject
- (BOOL)_setAXTimeout:(double)seconds error:(unsigned long *)error;
@end
@implementation BadPointer
- (BOOL)_setAXTimeout:(double)seconds error:(unsigned long *)error { abort(); }
@end
@interface IPURBridge:NSObject
+ (id)axClient;
+ (NSDictionary *)configureAXTimeout:(double)seconds;
@end
@implementation IPURBridge
+ (id)axClient { return mode==1 ? nil : mode==2 ? [Bad new] : mode==3 ? [NSObject new] : mode==10 ? [BadPointer new] : [Good new]; }
__METHOD__
@end
static void check(BOOL ok,NSString *message) { if(!ok){NSLog(@"%@",message);abort();} }
int main(void) {@autoreleasepool {
 for(int i=0;i<11;i++) {
  mode=i;remoteCalls=0;setCalls=0;current=60;
  NSDictionary *r=[IPURBridge configureAXTimeout:i==5 ? NAN : 5];
  NSData *data=[NSJSONSerialization dataWithJSONObject:r options:0 error:NULL];
  check(data!=nil,@"configuration status must be JSON-safe");
  NSString *json=[[NSString alloc]initWithData:data encoding:NSUTF8StringEncoding];
  if(i<=3||i==5||i==6||i==10) check(remoteCalls==0&&setCalls==0,@"unavailable/unproven API or timeout must not call setters");
  if(i==4) check(remoteCalls==1&&setCalls==0&&![r[@"remote_acknowledged"] boolValue],@"remote refusal must not change client timeout");
  if(i==7) check(remoteCalls==1&&setCalls==1&&[r[@"client_after"] doubleValue]==5&&[json containsString:@"\"client_matches\":true"],@"valid configuration must expose a real JSON boolean");
  if(i==8) check([r[@"reason"] isEqual:@"timeout_configuration_exception"],@"setter exceptions must stay explicit");
  if(i==9) check([r[@"client_after"] isEqual:NSNull.null]&&[json containsString:@"\"client_matches\":false"],@"an unproven value after setting is not a configured timeout");
 }
 puts("native AX timeout configuration: 11 ABI/state cases passed; no XCTest or device");
}return 0;}
'''.replace('__METHOD__',method)
with tempfile.TemporaryDirectory(prefix='ipu-native-ax-timeout-') as work:
    path=Path(work)
    (path/'probe.m').write_text(fixture)
    subprocess.run(['xcrun','clang','-fobjc-arc','-framework','Foundation',str(path/'probe.m'),'-o',str(path/'probe')],check=True)
    subprocess.run([str(path/'probe')],check=True)
