#!/usr/bin/env python3
"""Check Safari alert steps through MCP -> daemon -> native Runner on a fresh Simulator.

Requires an explicit built xctestrun and daemon/MCP binaries. Uses only local
synthetic webpages, never a user's existing Simulator or physical device.
JavaScript callbacks independently prove the result; no mutation is retried.
"""
import argparse
import hashlib
import re
import json, os, pathlib, plistlib, secrets, shutil, signal, socket, subprocess, sys, threading, time, urllib.error, urllib.parse, urllib.request, uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
ROOT=pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0,str(ROOT/'scripts'))
from runner_auth import authorization
from mcp_probe_peer import Peer, payload, stop

parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument('--xctestrun',type=pathlib.Path,required=True)
parser.add_argument('--daemon',type=pathlib.Path,required=True)
parser.add_argument('--mcp',type=pathlib.Path,required=True)
parser.add_argument('--out',type=pathlib.Path,required=True)
parser.add_argument('--runtime',required=True)
parser.add_argument('--record-native-source',action='store_true',help='record one read-only source diagnostic while the first synthetic dialog is visible')
args=parser.parse_args()
recipe=args.xctestrun.resolve(strict=True)
daemon_binary=args.daemon.resolve(strict=True)
mcp_binary=args.mcp.resolve(strict=True)
assert args.runtime.startswith('com.apple.CoreSimulator.SimRuntime.iOS-'), 'requires an iOS Simulator runtime' 
run_id=str(uuid.uuid4())
out=args.out.resolve();out.mkdir(mode=0o700,parents=True,exist_ok=False)
state={'script_sha256':hashlib.sha256(pathlib.Path(__file__).read_bytes()).hexdigest(),'run_id':run_id,'scope':'MCP/daemon/native Runner on a fresh owned iOS Simulator; not physical-device evidence','events':[],'cases':[], 'runtime':args.runtime,'recipe_sha256':hashlib.sha256(recipe.read_bytes()).hexdigest()}
def save(): (out/'result.json').write_text(json.dumps(state,indent=2))
def log(**data): print(json.dumps(data),flush=True)
def cmd(*args,timeout=120):
 p=subprocess.run([str(x) for x in args],capture_output=True,text=True,timeout=timeout)
 if p.returncode: raise RuntimeError('command failed: '+str(args[:3])+' '+p.stderr[-1500:])
 return p.stdout.strip()
def port():
 with socket.socket() as s: s.bind(('127.0.0.1',0));return s.getsockname()[1]
token=secrets.token_hex(32);runner_port=port();server=None;process=None;sim=None;peer=None;daemon_process=None
opener=urllib.request.build_opener(urllib.request.ProxyHandler({}))
def native(path,body=None,timeout=30):
 raw=None if body is None else json.dumps(body).encode();method='GET' if body is None else 'POST'
 req=urllib.request.Request(f'http://127.0.0.1:{runner_port}'+path,data=raw,headers={'Content-Type':'application/json','Authorization':authorization(token,method,path,raw or b'')})
 started=time.monotonic()
 try:
  with opener.open(req,timeout=timeout) as response: status=response.status;data=response.read();headers=dict(response.headers)
 except urllib.error.HTTPError as e: status=e.code;data=e.read();headers=dict(e.headers)
 try: value=json.loads(data)
 except ValueError: value=data.decode(errors='replace')[:2000]
 return {'status':status,'body':value,'headers':headers,'ms':round((time.monotonic()-started)*1000)}
class Page(BaseHTTPRequestHandler):
 def log_message(self,*args): pass
 def do_GET(self):
  query=urllib.parse.parse_qs(urllib.parse.urlsplit(self.path).query)
  if self.path.startswith('/receipt'):
   state['events'].append(query)
   with (out/'page-events.jsonl').open('a') as journal: journal.write(json.dumps(query)+'\n')
   self.send_response(200);self.end_headers();self.wfile.write(b'ok');return
  mode=query.get('mode',['alert'])[0];case=query.get('case',['0'])[0]
  script={'alert':'alert("IPU471 alert"); const answer="closed";', 'confirm':'const answer=String(confirm("IPU471 confirm"));','prompt':'const answer=String(prompt("IPU471 prompt","seed"));'}[mode]
  page=f'''<!doctype html><meta name="viewport" content="width=device-width"><title>IPU471</title><h1>IPU471 fixture</h1><p id="state">waiting</p><script>setTimeout(()=>{{{script} document.getElementById('state').textContent='returned:'+answer;fetch('/receipt?case={case}&answer='+encodeURIComponent(answer));}},800);</script>'''
  self.send_response(200);self.send_header('Content-Type','text/html');self.end_headers();self.wfile.write(page.encode())
def rows(tree):
 if isinstance(tree,dict):
  yield tree
  for child in tree.get('children',[]): yield from rows(child)
def tap(node):
 r=node['rect'];x=r['x']+r['width']/2;y=r['y']+r['height']/2
 return native('/actions',{'actions':[{'type':'pointer','id':'probe','parameters':{'pointerType':'touch'},'actions':[{'type':'pointerMove','duration':0,'x':x,'y':y},{'type':'pointerDown','button':0},{'type':'pause','duration':80},{'type':'pointerUp','button':0}]}]})
try:
 config=plistlib.loads(recipe.read_bytes());targets=[x for x in config.values() if isinstance(x,dict) and 'TestHostPath' in x]
 if not targets: targets=[x for c in config.get('TestConfigurations',[]) for x in c.get('TestTargets',[]) if 'TestHostPath' in x]
 assert len(targets)==1
 host=pathlib.Path(targets[0]['TestHostPath'].replace('__TESTROOT__',str(recipe.parent))).resolve()
 host.relative_to(recipe.parent)
 assert plistlib.loads((host/'Info.plist').read_bytes())['CFBundleIdentifier']=='com.leeguoo.iphone-use.runner.xctrunner'
 runtimes=json.loads(cmd('xcrun','simctl','list','runtimes','--json'))['runtimes']
 assert any(r['identifier']==args.runtime and r.get('isAvailable') is True for r in runtimes), 'runtime unavailable'
 state['runner_binary_sha256']=hashlib.sha256((host/'PlugIns/iPhoneUse.xctest/iPhoneUse').read_bytes()).hexdigest()
 state['daemon_sha256']=hashlib.sha256(daemon_binary.read_bytes()).hexdigest()
 state['mcp_sha256']=hashlib.sha256(mcp_binary.read_bytes()).hexdigest()
 name='ipu-471-safari-'+run_id[:8]
 sim=cmd('xcrun','simctl','create',name,'com.apple.CoreSimulator.SimDeviceType.iPhone-17-Pro-Max',args.runtime);uuid.UUID(sim)
 devices=json.loads(cmd('xcrun','simctl','list','devices','--json'))['devices']
 assert sum(d['udid']==sim and d['name']==name for d in devices.get(args.runtime,[]))==1, 'owned Simulator identity mismatch'
 state.update(simulator=sim,runner_port=runner_port,output=str(out));save();log(phase='booting',simulator=sim,output=str(out))
 cmd('xcrun','simctl','boot',sim);cmd('xcrun','simctl','bootstatus',sim,'-b',timeout=150);cmd('xcrun','simctl','install',sim,host)
 env={k:v for k,v in os.environ.items() if not k.startswith(('IPU_','TEST_RUNNER_IPU_','IPHONE_USE_','PHONE_REMOTE_','SIMCTL_CHILD_'))}
 env.update(TEST_RUNNER_IPU_RUNNER_PORT=str(runner_port),TEST_RUNNER_IPU_RUNNER_MJPEG_PORT='0',TEST_RUNNER_IPU_RUNNER_TOKEN=token,TEST_RUNNER_IPU_DAEMON_PORT='0',TEST_RUNNER_IPU_RUNNER_EXIT_NOTICE='0')
 with (out/'xcode.log').open('wb') as logfile:
  process=subprocess.Popen(['xcodebuild','test-without-building','-xctestrun',str(recipe),'-destination','platform=iOS Simulator,id='+sim,'-only-testing:IPhoneUseRunnerUITests/RunnerTests/testServe','-parallel-testing-enabled','NO'],env=env,stdout=logfile,stderr=subprocess.STDOUT,start_new_session=True)
 deadline=time.monotonic()+150
 while time.monotonic()<deadline:
  if process.poll() is not None: raise RuntimeError('owned XCTest exited before ready')
  try:
   health=native('/status',timeout=2)
   if health['status']==200: break
  except (OSError,urllib.error.URLError): pass
  time.sleep(.5)
 else: raise RuntimeError('owned Runner did not become ready')
 state['health']=health;save();log(phase='runner_ready',simulator=sim)
 state_dir=out/'state';state_dir.mkdir(mode=0o700)
 token_file=state_dir/'runner-token';token_file.write_text(token);token_file.chmod(0o600)
 daemon_port=port();owner='safari-'+run_id[:8]
 child_env=dict(env, IPHONE_USE_HOST='127.0.0.1', IPHONE_USE_PORT=str(daemon_port),
   IPHONE_USE_INSTANCE=owner, IPHONE_USE_STATE_DIR=str(state_dir), IPHONE_USE_SIMULATOR=sim,
   IPHONE_USE_RUNNER_MANAGED='0', IPHONE_USE_RUNNER_URL=f'http://127.0.0.1:{runner_port}',
   IPHONE_USE_RUNNER_MJPEG_URL=f'http://127.0.0.1:{runner_port}', IPU_RUNNER_TOKEN_FILE=str(token_file),
   IPHONE_USE_AGENT_TOKEN=token, IPHONE_USE_PASSWORD='fixture-'+token,
   IPHONE_USE_AUTO_FOCUS='0', IPHONE_USE_IDLE_RELEASE_SECS='0', IPHONE_USE_FLOWS_NO_AUTO_UPDATE='1',
   IPHONE_USE_NO_UPDATE_CHECK='1')
 with (out/'daemon.log').open('w') as logfile:
  daemon_process=subprocess.Popen([str(daemon_binary),'serve'],env=child_env,stdout=logfile,stderr=logfile,start_new_session=True)
 def daemon_status():
  req=urllib.request.Request(f'http://127.0.0.1:{daemon_port}/agent/status',headers={'Authorization':'Bearer '+token})
  with opener.open(req,timeout=4) as response: return json.load(response)
 until=time.monotonic()+60
 while True:
  if daemon_process.poll() is not None: raise RuntimeError('owned daemon stopped before ready')
  try:
   status=daemon_status()
   assert status.get('target')=='simulator' and status.get('udid')==sim, 'wrong daemon target'
   if status.get('drivable') is True: break
  except (OSError,ValueError): pass
  if time.monotonic()>=until: raise RuntimeError('owned daemon readiness deadline')
  time.sleep(.2)
 peer_env=dict(child_env,IPHONE_USE_URL=f'http://127.0.0.1:{daemon_port}',IPHONE_USE_TOKEN=token,IPHONE_USE_OWNER=owner,IPHONE_USE_MCP_PREWARM='0',IPHONE_USE_MCP_STRUCTURED='full')
 peer=Peer([str(mcp_binary)],peer_env,out/'mcp.log')
 _,_,bound=payload(peer.request('tools/call',{'name':'phone_status','arguments':{}},timeout=15))
 assert bound.get('target')=='simulator' and bound.get('udid')==sim and bound.get('drivable') is True, 'MCP target mismatch'
 state['daemon_target']={key:bound.get(key) for key in ('target','udid','drivable')};save()
 log(phase='mcp_ready',simulator=sim)

 server=ThreadingHTTPServer(('127.0.0.1',0),Page);threading.Thread(target=server.serve_forever,daemon=True).start()
 # First launch can present Safari's own welcome sheet. Never touch another app.
 cmd('xcrun','simctl','launch',sim,'com.apple.mobilesafari');time.sleep(2)
 for i in range(4):
  source=native('/source?format=json&max_depth=32&max_nodes=1500&extension_calls=0');(out/f'welcome-{i}.json').write_text(json.dumps(source,indent=2))
  tree=source['body'].get('value',{}) if isinstance(source['body'],dict) else {}
  buttons=[n for n in rows(tree) if n.get('type')=='XCUIElementTypeButton' and n.get('label') in ('Continue','Start Browsing','Not Now','继续','开始浏览','暂不') and n.get('rect',{}).get('width',0)>0]
  if len(buttons)!=1: break
  state['welcome_button']=buttons[0].get('label');state['welcome_action']=tap(buttons[0]);save();time.sleep(1)
 cases=[(mode,action,expected,observe) for observe in (False,True)
   for mode,action,expected in [('alert','dismiss','closed'),('confirm','dismiss','false'),
     ('confirm','accept','true'),('prompt','dismiss','null'),('prompt','accept','seed'),('confirm','named','true')]]
 for i,(mode,action,expected,observe) in enumerate(cases):
  case=str(i);url=f'http://127.0.0.1:{server.server_port}/?mode={mode}&case={case}'
  cmd('xcrun','simctl','openurl',sim,url)
  before=None
  for _ in range(8):
   time.sleep(.5);before=native('/alert',timeout=20)
   if before['status']==200 and before['body'].get('value',{}).get('text')==f'IPU471 {mode}': break
  record={'mode':mode,'action':action,'default_observe':observe,'before':before};state['cases'].append(record);save()
  if not before or before['status']!=200 or before['body'].get('value',{}).get('text')!=f'IPU471 {mode}':
   (out/'missing-dialog-source.json').write_text(json.dumps(native('/source?format=json'),indent=2));raise RuntimeError('fixture dialog was not visible; no alert action sent')
  if args.record_native_source and i==0:
   record['native_source_before']=native('/source?format=json&max_depth=32&max_nodes=1500&extension_calls=0')
   save()
  # Native /alert is a read-only precondition. The sole mutation goes through MCP.
  current=daemon_status()
  assert current.get('target')=='simulator' and current.get('udid')==sim and current.get('owner') in (None,owner), 'owned target changed'
  step={'kind':'alert'}
  if action=='named': step['button']=before['body']['value']['buttons'][-1]
  else: step['action']=action
  arguments={'steps':[step]}
  if not observe: arguments['observe']=False
  # Omit observe in the second pass to exercise the real MCP default.
  try: reply=peer.request('tools/call',{'name':'phone_run_steps','arguments':arguments},timeout=60)
  except TimeoutError: reply=peer.wait(60) # Same pending handle; never replay the step.
  tool,text,body=payload(reply)
  record['mutation']={'is_error':tool.get('isError',False),'body':body};save()
  time.sleep(.8);record['after']=native('/alert',timeout=20)
  until=time.monotonic()+5
  while time.monotonic()<until and not any(e.get('case')==[case] for e in state['events']): time.sleep(.1)
  record['receipt']=[e for e in state['events'] if e.get('case')==[case]]
  record['passed']=record['mutation']['is_error'] is False and record['mutation']['body'].get('ok') is True and record['after']['status']==404 and len(record['receipt'])==1 and record['receipt'][0].get('answer')==[expected]
  save();log(phase='case_complete',mode=mode,action=action,passed=record['passed'],default_observe=observe,mcp_is_error=record['mutation']['is_error'],receipts=record['receipt'])
  if not record['passed']: break
 state['passed']=len(state['cases'])==12 and all(c.get('passed') for c in state['cases'])
except Exception as e:
 state['error']=str(e);log(phase='failed',error=str(e))
finally:
 if peer:
  try: peer.close()
  except Exception as e: state.setdefault('cleanup_errors',[]).append('MCP: '+str(e))
 try: stop(daemon_process)
 except Exception as e: state.setdefault('cleanup_errors',[]).append('daemon: '+str(e))
 if server: server.shutdown();server.server_close()
 if process and process.poll() is None:
  os.killpg(process.pid,signal.SIGTERM)
  try: process.wait(timeout=20)
  except subprocess.TimeoutExpired: os.killpg(process.pid,signal.SIGKILL);process.wait(timeout=10)
 if sim:
  for action in ('shutdown','delete'):
   try: cmd('xcrun','simctl',action,sim,timeout=40)
   except Exception as e: state.setdefault('cleanup_errors',[]).append(str(e))
 # Count the existing native dispatch log; never create another UI action to verify.
 if (out/'xcode.log').exists():
  lines=(out/'xcode.log').read_text(errors='replace').splitlines()
  posts=[line for line in lines if re.search(r'ipu-runner: POST /(?:session/[^/\s]+/)?alert/(?:accept|dismiss) ->',line)]
  state['native_alert_posts_logged']=len(posts)
  if state.get('passed') and len(posts)!=12:
   state['passed']=False;state['error']='native alert dispatch count did not match the twelve explicit MCP steps'
 # All state and tokens belong to this fresh output directory, never a user instance.
 if (out/'state').exists(): shutil.rmtree(out/'state')
 for name in ('xcode.log','daemon.log','mcp.log'):
  path=out/name
  if path.exists(): path.write_text(path.read_text(errors='replace').replace(token,'<redacted>'))
 save();log(phase='finished',passed=state.get('passed',False),output=str(out),cleanup_errors=state.get('cleanup_errors',[]))
sys.exit(0 if state.get('passed') and not state.get('cleanup_errors') else 1)
