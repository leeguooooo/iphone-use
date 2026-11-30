#!/usr/bin/env python3
"""Compare baseline and bounded AX requests while an owned fixture main thread is frozen.

Requires a built Simulator Runner. No existing Simulator or physical device is
selected. The fixture independently acknowledges its fault before the one
native snapshot request per phase; a missed fault cannot pass acceptance.
"""
import argparse
import hashlib,json,os,pathlib,plistlib,signal,subprocess,sys,time,uuid
ROOT=pathlib.Path(__file__).resolve().parents[1]
parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument('--xctestrun',type=pathlib.Path,required=True)
parser.add_argument('--out',type=pathlib.Path,required=True)
parser.add_argument('--runtime',required=True)
args=parser.parse_args()
recipe=args.xctestrun.resolve(strict=True)
assert args.runtime.startswith('com.apple.CoreSimulator.SimRuntime.iOS-')
out=args.out.resolve();out.mkdir(mode=0o700,parents=True,exist_ok=False)
run_id=str(uuid.uuid4());sim=process=None
result={'run_id':run_id,'scope':'fresh owned Simulator; actual blocked fixture main thread and native XCTest AX requests','passed':False,'phases':[],'cleanup_errors':[]}
def command(*args,timeout=120):
 p=subprocess.run([str(x) for x in args],capture_output=True,text=True,timeout=timeout)
 if p.returncode: raise RuntimeError(str(args[:3])+': '+p.stderr[-1600:])
 return p.stdout.strip()
def save(): (out/'result.json').write_text(json.dumps(result,indent=2))
def wait(path,timeout=100):
 global host_docs
 last_refresh=0
 until=time.monotonic()+timeout
 while time.monotonic()<until:
  if path.name.startswith('ax-') and time.monotonic()-last_refresh>1:
   # XCTest may reinstall its host; do not keep the pre-launch data directory.
   try: host_docs=pathlib.Path(command('xcrun','simctl','get_app_container',sim,host_bundle,'data'))/'Documents'
   except RuntimeError: pass
   path=host_docs/path.name;last_refresh=time.monotonic()
  if path.exists():
   value=json.loads(path.read_text());assert value['run_id']==run_id,'stale receipt';return value
  if process is not None and process.poll() is not None: raise RuntimeError('XCTest exited before '+path.name)
  time.sleep(.05)
 raise RuntimeError('receipt deadline: '+path.name)
try:
 app=out/'TimeoutFixture.app';app.mkdir()
 sdk=command('xcrun','--sdk','iphonesimulator','--show-sdk-path')
 source=ROOT/'scripts/fixtures/snapshot-timeout/TimeoutFixture.swift'
 command('xcrun','swiftc','-swift-version','5','-parse-as-library','-sdk',sdk,'-target','arm64-apple-ios17.0-simulator','-framework','UIKit',source,'-o',app/'TimeoutFixture')
 bundle='com.leeguoo.iphone-use.snapshot-fixture'
 info={'CFBundleExecutable':'TimeoutFixture','CFBundleIdentifier':bundle,'CFBundleName':'TimeoutFixture','CFBundlePackageType':'APPL','CFBundleVersion':'1','CFBundleShortVersionString':'1.0','CFBundleSupportedPlatforms':['iPhoneSimulator'],'MinimumOSVersion':'17.0','UIDeviceFamily':[1],'UILaunchScreen':{},'UIApplicationSceneManifest':{'UIApplicationSupportsMultipleScenes':False,'UISceneConfigurations':{'UIWindowSceneSessionRoleApplication':[{'UISceneConfigurationName':'Default','UISceneDelegateClassName':'TimeoutFixture.TimeoutScene'}]}}}
 (app/'Info.plist').write_bytes(plistlib.dumps(info));command('codesign','--force','--sign','-',app)
 result['probe_script_sha256']=hashlib.sha256(pathlib.Path(__file__).read_bytes()).hexdigest()
 result['fixture_source_sha256']=hashlib.sha256(source.read_bytes()).hexdigest()
 result['fixture_binary_sha256']=hashlib.sha256((app/'TimeoutFixture').read_bytes()).hexdigest()
 result['recipe_sha256']=hashlib.sha256(recipe.read_bytes()).hexdigest()
 config=plistlib.loads(recipe.read_bytes());targets=[x for x in config.values() if isinstance(x,dict) and 'TestHostPath' in x]
 if not targets: targets=[x for c in config.get('TestConfigurations',[]) for x in c.get('TestTargets',[]) if 'TestHostPath' in x]
 assert len(targets)==1
 host=pathlib.Path(targets[0]['TestHostPath'].replace('__TESTROOT__',str(recipe.parent))).resolve();host.relative_to(recipe.parent)
 host_bundle=plistlib.loads((host/'Info.plist').read_bytes())['CFBundleIdentifier'];assert host_bundle=='com.leeguoo.iphone-use.runner.xctrunner'
 runtimes=json.loads(command('xcrun','simctl','list','runtimes','--json'))['runtimes']
 assert any(r['identifier']==args.runtime and r.get('isAvailable') is True for r in runtimes)
 name='ipu-463-timeout-'+run_id[:8]
 sim=command('xcrun','simctl','create',name,'com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro-Max',args.runtime);uuid.UUID(sim)
 devices=json.loads(command('xcrun','simctl','list','devices','--json'))['devices']
 assert sum(d['udid']==sim and d['name']==name for d in devices.get(args.runtime,[]))==1
 result['runner_binary_sha256']=hashlib.sha256((host/'PlugIns/iPhoneUse.xctest/iPhoneUse').read_bytes()).hexdigest()
 result['runtime']=args.runtime
 result['simulator']=sim;save();print(json.dumps({'phase':'booting','simulator':sim,'output':str(out)}),flush=True)
 command('xcrun','simctl','boot',sim);command('xcrun','simctl','bootstatus',sim,'-b',timeout=160)
 command('xcrun','simctl','install',sim,app);command('xcrun','simctl','install',sim,host)
 fixture_docs=pathlib.Path(command('xcrun','simctl','get_app_container',sim,bundle,'data'))/'Documents'
 host_docs=pathlib.Path(command('xcrun','simctl','get_app_container',sim,host_bundle,'data'))/'Documents'
 env={k:v for k,v in os.environ.items() if not k.startswith(('IPU_','TEST_RUNNER_IPU_','IPHONE_USE_','PHONE_REMOTE_','SIMCTL_CHILD_'))};env['TEST_RUNNER_IPU_AX_TIMEOUT_PROBE_RUN_ID']=run_id
 with (out/'xcode.log').open('w') as log:
  process=subprocess.Popen(['xcodebuild','test-without-building','-xctestrun',str(recipe),'-destination','platform=iOS Simulator,id='+sim,'-only-testing:IPhoneUseRunnerUITests/RunnerTests/testAXTimeoutProbe','-parallel-testing-enabled','NO','-resultBundlePath',str(out/'XCTest.xcresult')],env=env,stdout=log,stderr=subprocess.STDOUT,start_new_session=True)
 for phase in range(2):
  ready=wait(host_docs/f'ax-ready-{phase}.json')
  marker=json.dumps({'run_id':run_id}).encode()
  trigger=fixture_docs/f'freeze-trigger-{phase}.json';temporary=trigger.with_suffix('.tmp');temporary.write_bytes(marker);os.replace(temporary,trigger)
  begin=wait(fixture_docs/f'freeze-begin-{phase}.json')
  assert begin['pid']==ready['pid'] and begin['main_thread'] is True
  trigger=host_docs/f'ax-trigger-{phase}.json';temporary=trigger.with_suffix('.tmp');temporary.write_bytes(marker);os.replace(temporary,trigger)
  answer=wait(host_docs/f'ax-result-{phase}.json')
  answer['freeze_end_seen_at_recovery']=(fixture_docs/f'freeze-end-{phase}.json').exists()
  answer['freeze_begin']=begin;answer['ready']=ready
  result['phases'].append(answer);save();print(json.dumps({'phase':'result','data':answer}),flush=True)
 result['xcode_exit']=process.wait(timeout=60)
 baseline,candidate=result['phases']
 result['fault_exercised']=baseline['snapshot_ms']>=8000
 result['passed']=(result['xcode_exit']==0 and result['fault_exercised']
  and candidate['config'].get('remote_acknowledged') is True
  and candidate['config'].get('client_matches') is True
  and candidate['snapshot_ms']<6000 and candidate['snapshot_ms']<baseline['snapshot_ms']*.6
  and candidate['recovery_ok'] is True and candidate['recovery_ms']<3000
  and candidate['freeze_end_seen_at_recovery'] is False)
except Exception as e:
 result['error']=str(e);print(json.dumps({'phase':'failed','error':str(e)}),flush=True)
finally:
 if process and process.poll() is None:
  os.killpg(process.pid,signal.SIGTERM)
  try:process.wait(timeout=20)
  except subprocess.TimeoutExpired:os.killpg(process.pid,signal.SIGKILL);process.wait(timeout=10)
 if sim:
  for action in ('shutdown','delete'):
   try:command('xcrun','simctl',action,sim,timeout=40)
   except Exception as e:result['cleanup_errors'].append(str(e))
 save();print(json.dumps({'phase':'finished','passed':result['passed'],'output':str(out),'cleanup_errors':result['cleanup_errors']}),flush=True)

sys.exit(0 if result.get("passed") and not result["cleanup_errors"] else 1)
